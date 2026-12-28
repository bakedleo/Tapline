// Signs SHA256SUMS the way minisign does ("ED": Ed25519 over the file's BLAKE2b-512), with Tapline's release key.
//   node tools/sign-release.mjs <SHA256SUMS> <version>     (the key: 40 bytes on stdin, key id + Ed25519 seed)
// Writes <SHA256SUMS>.minisig; the trusted comment names the version, which the updater checks.
import { createHash, createPrivateKey, sign } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";

const [file, version] = process.argv.slice(2);
if (!file || !version) { console.error("usage: sign-release.mjs SHA256SUMS VERSION < key"); process.exit(2); }
const key = readFileSync(0);
if (key.length !== 40) { console.error("the key must be 40 bytes"); process.exit(2); }
const id = key.subarray(0, 8), seed = key.subarray(8);
// PKCS#8 wrapper of a raw Ed25519 seed
const pkcs8 = Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), seed]);
const privateKey = createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" });

const data = readFileSync(file);
const hash = createHash("blake2b512").update(data).digest();
const sig = sign(null, hash, privateKey);
const sigBlock = Buffer.concat([Buffer.from("ED"), id, sig]);
const comment = `timestamp:${Math.floor(Date.now() / 1000)}\tfile:SHA256SUMS\tversion:${version}`;
const global = sign(null, Buffer.concat([sig, Buffer.from(comment)]), privateKey);
const idHex = Buffer.from(id).reverse().toString("hex").toUpperCase();
writeFileSync(file + ".minisig",
    `untrusted comment: signature from Tapline release key ${idHex}\n${sigBlock.toString("base64")}\ntrusted comment: ${comment}\n${global.toString("base64")}\n`);
console.log(`signed ${file} for ${version}`);
