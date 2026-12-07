// Signs installers for the app's automatic updates, and makes the key.
//
//   node scripts/update-signing.mjs keygen
//       Writes a new private key (keep it secret, back it up) and prints the
//       public key to put in app/src-tauri/src/update.rs.
//   node scripts/update-signing.mjs sign <film-cast-setup-X.Y.Z.exe> <X.Y.Z>
//       Writes <installer>.sig, which is uploaded to the release with it.
//
// The private key is read from FILM_CAST_UPDATE_KEY, else
// %USERPROFILE%\.film-cast\update-signing-key.pem. Without the key, releases
// can still be made, but the app will not install them by itself.
//
// The signature (Ed25519, hex) covers "film-cast-update\n<version>\n<sha256 of
// the installer, hex>\n", so an installer can't be passed off as another version.

import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, sign } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";

const keyPath = process.env.FILM_CAST_UPDATE_KEY || join(homedir(), ".film-cast", "update-signing-key.pem");

/** The raw 32-byte Ed25519 public key, hex. */
function publicHex(privateKey) {
  const der = createPublicKey(privateKey).export({ format: "der", type: "spki" });
  return der.subarray(der.length - 32).toString("hex");
}

function message(version, sha256hex) {
  return Buffer.from(`film-cast-update\n${version}\n${sha256hex}\n`);
}

const [, , cmd, file, version] = process.argv;
if (cmd === "keygen") {
  if (existsSync(keyPath)) throw new Error(`${keyPath} already exists; not replacing it`);
  const { privateKey } = generateKeyPairSync("ed25519");
  mkdirSync(dirname(keyPath), { recursive: true });
  writeFileSync(keyPath, privateKey.export({ format: "pem", type: "pkcs8" }), { mode: 0o600 });
  console.log(`private key: ${keyPath}`);
  console.log(`public key:  ${publicHex(privateKey)}`);
} else if (cmd === "sign" && file && version) {
  if (!existsSync(keyPath)) {
    console.log(`No update signing key at ${keyPath}: ${file} not signed.`);
    process.exit(0);
  }
  const key = createPrivateKey(readFileSync(keyPath));
  const sha = createHash("sha256").update(readFileSync(file)).digest("hex");
  const sig = sign(null, message(version, sha), key).toString("hex");
  writeFileSync(`${file}.sig`, sig + "\n");
  console.log(`Signed: ${file}.sig (key ${publicHex(key).slice(0, 16)}…)`);
} else {
  console.error("usage: update-signing.mjs keygen | sign <installer> <version>");
  process.exit(2);
}
