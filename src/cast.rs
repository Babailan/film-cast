//! Google Cast v2 sender: TLS on port 8009, length-prefixed protobuf
//! `CastMessage` frames carrying JSON payloads.
//!
//! Only the public namespaces and Google's Default Media Receiver are used.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use prost::Message as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
/// Google's Default Media Receiver; plays HLS/DASH/MP4 without registration.
pub const DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";

const SENDER_ID: &str = "sender-0";
const PLATFORM_ID: &str = "receiver-0";
const MAX_FRAME: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Wire format of one Cast v2 frame (cast_channel.proto, proto2).
#[derive(Clone, PartialEq, prost::Message)]
pub struct CastMessage {
    /// CASTV2_1_0 = 0
    #[prost(int32, required, tag = "1")]
    pub protocol_version: i32,
    #[prost(string, required, tag = "2")]
    pub source_id: String,
    #[prost(string, required, tag = "3")]
    pub destination_id: String,
    #[prost(string, required, tag = "4")]
    pub namespace: String,
    /// STRING = 0, BINARY = 1
    #[prost(int32, required, tag = "5")]
    pub payload_type: i32,
    #[prost(string, optional, tag = "6")]
    pub payload_utf8: Option<String>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub payload_binary: Option<Vec<u8>>,
}

impl CastMessage {
    fn json(dest: &str, namespace: &str, payload: &Value) -> Self {
        CastMessage {
            protocol_version: 0,
            source_id: SENDER_ID.into(),
            destination_id: dest.into(),
            namespace: namespace.into(),
            payload_type: 0,
            payload_utf8: Some(payload.to_string()),
            payload_binary: None,
        }
    }
}

/// A track as the device lists it in MEDIA_STATUS.
#[derive(Debug, Clone, Default)]
pub struct MediaTrack {
    pub id: i64,
    /// TEXT, AUDIO or VIDEO.
    pub kind: String,
    pub name: Option<String>,
    pub language: Option<String>,
    /// For HLS renditions, usually the rendition playlist URL.
    pub content_id: Option<String>,
}

/// Latest playback state reported by the receiver.
#[derive(Debug, Clone, Default)]
pub struct PlayerStatus {
    pub connected: bool,
    /// IDLE, BUFFERING, PLAYING, PAUSED (empty before the first status).
    pub player_state: String,
    pub idle_reason: Option<String>,
    pub current_time: f64,
    pub media_session_id: Option<i64>,
    /// End of the range the player will seek in, for streams it treats as
    /// live (growing playlists). Seeks past it are clamped by the device.
    pub seekable_end: Option<f64>,
    /// Text tracks currently shown (as reported by the device).
    pub active_tracks: Vec<i64>,
    /// Tracks the device found in the loaded media (HLS renditions get ids
    /// assigned by the device). Updated whenever a status carries them.
    pub tracks: Vec<MediaTrack>,
    pub volume: Option<f64>,
    pub muted: bool,
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>;

pub struct CastClient {
    tx: mpsc::UnboundedSender<CastMessage>,
    next_id: AtomicI64,
    pending: Pending,
    status_tx: Arc<watch::Sender<PlayerStatus>>,
    transport_id: Mutex<Option<String>>,
}

impl CastClient {
    /// Open the TLS channel, send CONNECT and start the heartbeat.
    pub async fn connect(addr: SocketAddr) -> Result<Arc<Self>> {
        let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr))
            .await
            .context("timed out connecting to the Cast device")??;
        tcp.set_nodelay(true)?;
        let connector = TlsConnector::from(Arc::new(tls_config()?));
        let tls = connector
            .connect(rustls::pki_types::ServerName::from(addr.ip()), tcp)
            .await
            .context("TLS handshake with the Cast device failed")?;
        tracing::info!("connected to Cast device {addr}");
        let (mut rd, mut wr) = tokio::io::split(tls);

        let (tx, mut rx) = mpsc::unbounded_channel::<CastMessage>();
        let pending: Pending = Arc::default();
        let (status_tx, _) = watch::channel(PlayerStatus {
            connected: true,
            ..Default::default()
        });
        let status_tx = Arc::new(status_tx);

        // Writer.
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let buf = msg.encode_to_vec();
                let len = (buf.len() as u32).to_be_bytes();
                if wr.write_all(&len).await.is_err() || wr.write_all(&buf).await.is_err() {
                    break;
                }
            }
        });

        // Reader.
        {
            let tx = tx.clone();
            let pending = pending.clone();
            let status_tx = status_tx.clone();
            tokio::spawn(async move {
                let result: Result<()> = async {
                    loop {
                        let mut len = [0u8; 4];
                        rd.read_exact(&mut len).await?;
                        let n = u32::from_be_bytes(len) as usize;
                        if n > MAX_FRAME {
                            bail!("oversized Cast frame ({n} bytes)");
                        }
                        let mut buf = vec![0u8; n];
                        rd.read_exact(&mut buf).await?;
                        let msg = CastMessage::decode(&buf[..])?;
                        handle_incoming(&msg, &tx, &pending, &status_tx);
                    }
                }
                .await;
                tracing::warn!("Cast connection closed: {result:?}");
                status_tx.send_modify(|s| s.connected = false);
                pending.lock().unwrap().clear();
            });
        }

        // Heartbeat: the device drops senders that stay silent.
        {
            let tx = tx.clone();
            tokio::spawn(async move {
                let ping = CastMessage::json(PLATFORM_ID, NS_HEARTBEAT, &json!({"type": "PING"}));
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if tx.send(ping.clone()).is_err() {
                        break;
                    }
                }
            });
        }

        let client = Arc::new(CastClient {
            tx,
            next_id: AtomicI64::new(1),
            pending,
            status_tx,
            transport_id: Mutex::new(None),
        });
        client.send(
            PLATFORM_ID,
            NS_CONNECTION,
            json!({"type": "CONNECT", "origin": {}}),
        )?;
        Ok(client)
    }

    pub fn status(&self) -> watch::Receiver<PlayerStatus> {
        self.status_tx.subscribe()
    }

    pub fn is_connected(&self) -> bool {
        self.status_tx.borrow().connected
    }

    fn send(&self, dest: &str, ns: &str, payload: Value) -> Result<()> {
        self.tx
            .send(CastMessage::json(dest, ns, &payload))
            .map_err(|_| anyhow!("Cast connection is closed"))
    }

    async fn request(&self, dest: &str, ns: &str, mut payload: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        payload["requestId"] = json!(id);
        let (otx, orx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, otx);
        self.send(dest, ns, payload)?;
        match tokio::time::timeout(REQUEST_TIMEOUT, orx).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(_)) => bail!("Cast connection closed while waiting for a reply"),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("Cast device did not reply in time")
            }
        }
    }

    /// Launch (or join) the Default Media Receiver and connect to it.
    pub async fn launch_media_receiver(&self) -> Result<String> {
        let mut reply = self
            .request(
                PLATFORM_ID,
                NS_RECEIVER,
                json!({"type": "LAUNCH", "appId": DEFAULT_MEDIA_RECEIVER}),
            )
            .await?;
        for _ in 0..15 {
            if reply["type"] == "LAUNCH_ERROR" {
                bail!(
                    "device refused to launch the media receiver: {}",
                    reply["reason"]
                );
            }
            if let Some(tid) = find_transport(&reply, DEFAULT_MEDIA_RECEIVER) {
                self.send(
                    &tid,
                    NS_CONNECTION,
                    json!({"type": "CONNECT", "origin": {}}),
                )?;
                *self.transport_id.lock().unwrap() = Some(tid.clone());
                tracing::info!("media receiver running (transport {tid})");
                return Ok(tid);
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
            reply = self
                .request(PLATFORM_ID, NS_RECEIVER, json!({"type": "GET_STATUS"}))
                .await?;
        }
        bail!("media receiver did not start")
    }

    fn transport(&self) -> Result<String> {
        self.transport_id
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("media receiver not launched"))
    }

    fn media_session(&self) -> Result<i64> {
        self.status_tx
            .borrow()
            .media_session_id
            .ok_or_else(|| anyhow!("nothing is loaded on the device"))
    }

    /// Send LOAD; returns the media session id.
    pub async fn load(
        &self,
        media: Value,
        current_time: f64,
        active_tracks: &[i64],
    ) -> Result<i64> {
        let tid = self.transport()?;
        let mut req = json!({
            "type": "LOAD",
            "media": media,
            "autoplay": true,
            "currentTime": current_time,
        });
        if !active_tracks.is_empty() {
            req["activeTrackIds"] = json!(active_tracks);
        }
        // Track ids belong to one LOAD; forget the previous media's.
        self.status_tx.send_modify(|s| s.tracks.clear());
        let reply = self.request(&tid, NS_MEDIA, req).await?;
        match reply["type"].as_str() {
            Some("MEDIA_STATUS") => reply["status"][0]["mediaSessionId"]
                .as_i64()
                .ok_or_else(|| anyhow!("LOAD reply had no media session")),
            other => bail!(
                "device rejected the stream ({}: {})",
                other.unwrap_or("?"),
                reply
                    .get("reason")
                    .or(reply.get("detailedErrorCode"))
                    .unwrap_or(&Value::Null)
            ),
        }
    }

    async fn media_command(&self, mut payload: Value) -> Result<()> {
        let tid = self.transport()?;
        payload["mediaSessionId"] = json!(self.media_session()?);
        let reply = self.request(&tid, NS_MEDIA, payload).await?;
        if reply["type"] == "INVALID_REQUEST" {
            // The media session is gone: the TV gave up on the stream (it
            // reports why as an ERROR message, logged when it arrives).
            if reply["reason"] == "INVALID_MEDIA_SESSION_ID" {
                bail!("the TV stopped the stream because it could not play it");
            }
            bail!("device rejected the command: {}", reply["reason"]);
        }
        Ok(())
    }

    pub async fn play(&self) -> Result<()> {
        self.media_command(json!({"type": "PLAY"})).await
    }
    pub async fn pause(&self) -> Result<()> {
        self.media_command(json!({"type": "PAUSE"})).await
    }
    pub async fn stop(&self) -> Result<()> {
        self.media_command(json!({"type": "STOP"})).await
    }
    pub async fn seek(&self, seconds: f64) -> Result<()> {
        self.media_command(
            json!({"type": "SEEK", "currentTime": seconds, "resumeState": "PLAYBACK_START"}),
        )
        .await
    }
    /// Show text track `track_ids` (empty = subtitles off).
    pub async fn set_active_tracks(&self, track_ids: &[i64]) -> Result<()> {
        self.media_command(json!({"type": "EDIT_TRACKS_INFO", "activeTrackIds": track_ids}))
            .await
    }
    pub async fn get_media_status(&self) -> Result<()> {
        let tid = self.transport()?;
        self.request(&tid, NS_MEDIA, json!({"type": "GET_STATUS"}))
            .await
            .map(|_| ())
    }
    pub async fn set_volume(&self, level: f64) -> Result<()> {
        self.request(
            PLATFORM_ID,
            NS_RECEIVER,
            json!({"type": "SET_VOLUME", "volume": {"level": level.clamp(0.0, 1.0)}}),
        )
        .await
        .map(|_| ())
    }
}

fn find_transport(status: &Value, app_id: &str) -> Option<String> {
    status["status"]["applications"]
        .as_array()?
        .iter()
        .find(|a| a["appId"] == app_id)?["transportId"]
        .as_str()
        .map(str::to_string)
}

fn handle_incoming(
    msg: &CastMessage,
    tx: &mpsc::UnboundedSender<CastMessage>,
    pending: &Pending,
    status_tx: &watch::Sender<PlayerStatus>,
) {
    let Some(text) = &msg.payload_utf8 else {
        return;
    };
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let kind = v["type"].as_str().unwrap_or("");
    tracing::trace!(ns = %msg.namespace, %kind, "cast <- {text}");

    if kind == "PING" {
        let _ = tx.send(CastMessage::json(
            &msg.source_id,
            NS_HEARTBEAT,
            &json!({"type": "PONG"}),
        ));
        return;
    }
    // Replies that report a failure: LOAD_FAILED, INVALID_REQUEST, …
    if matches!(
        kind,
        "LOAD_FAILED" | "LOAD_CANCELLED" | "INVALID_REQUEST" | "INVALID_PLAYER_STATE" | "ERROR"
            | "LAUNCH_ERROR"
    ) {
        tracing::warn!("Cast device replied {kind}: {text}");
    }
    if msg.namespace == NS_CONNECTION && kind == "CLOSE" {
        tracing::info!("Cast device closed the channel from {}", msg.source_id);
        status_tx.send_modify(|s| {
            s.media_session_id = None;
            s.player_state = "IDLE".into();
        });
    }
    if kind == "MEDIA_STATUS"
        && let Some(st) = v["status"].as_array().and_then(|a| a.first())
    {
        status_tx.send_modify(|s| {
            if let Some(id) = st["mediaSessionId"].as_i64() {
                s.media_session_id = Some(id);
            }
            if let Some(p) = st["playerState"].as_str() {
                s.player_state = p.to_string();
            }
            s.idle_reason = st["idleReason"].as_str().map(str::to_string);
            if let Some(t) = st["currentTime"].as_f64() {
                s.current_time = t;
            }
            s.seekable_end = st["liveSeekableRange"]["end"].as_f64();
            if let Some(ids) = st["activeTrackIds"].as_array() {
                s.active_tracks = ids.iter().filter_map(Value::as_i64).collect();
            } else if st["playerState"].is_string() {
                s.active_tracks.clear();
            }
            if let Some(tracks) = st["media"]["tracks"].as_array() {
                s.tracks = tracks
                    .iter()
                    .filter_map(|t| {
                        let text = |k: &str| t[k].as_str().map(str::to_string);
                        Some(MediaTrack {
                            id: t["trackId"].as_i64()?,
                            kind: text("type").unwrap_or_default(),
                            name: text("name"),
                            language: text("language"),
                            content_id: text("trackContentId"),
                        })
                    })
                    .collect();
            }
        });
    }
    if kind == "RECEIVER_STATUS" {
        let vol = &v["status"]["volume"];
        status_tx.send_modify(|s| {
            if let Some(l) = vol["level"].as_f64() {
                s.volume = Some(l);
            }
            if let Some(m) = vol["muted"].as_bool() {
                s.muted = m;
            }
        });
    }
    if let Some(id) = v["requestId"].as_i64().filter(|id| *id != 0)
        && let Some(waiter) = pending.lock().unwrap().remove(&id)
    {
        let _ = waiter.send(v);
    }
}

/// Cast devices present certificates signed by Google's device CA, not a
/// public CA, so standard verification cannot succeed. Senders on the LAN
/// accept the channel without checking the certificate chain (handshake
/// signatures are still verified).
fn tls_config() -> Result<rustls::ClientConfig> {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    struct CastDeviceVerifier(Arc<CryptoProvider>);

    impl ServerCertVerifier for CastDeviceVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    // `ring` avoids aws-lc's CMake/NASM build requirements on Windows.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(CastDeviceVerifier(provider)))
        .with_no_client_auth();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_defaults_are_encoded() {
        // proto2 `required` fields must be on the wire even when zero.
        let m = CastMessage::json("receiver-0", NS_HEARTBEAT, &json!({"type": "PING"}));
        let bytes = m.encode_to_vec();
        assert_eq!(bytes[0], 0x08); // field 1, varint
        assert_eq!(bytes[1], 0x00);
        assert_eq!(CastMessage::decode(&bytes[..]).unwrap(), m);
    }

    #[test]
    fn finds_transport_id() {
        let s = json!({"status": {"applications": [{"appId": "CC1AD845", "transportId": "t-1"}]}});
        assert_eq!(find_transport(&s, "CC1AD845").as_deref(), Some("t-1"));
    }
}
