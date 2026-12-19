// Makes tests/data/SHA256SUMS(.minisig) with a fixed test key (not the release key). Run from tests/data.
import { createPrivateKey, createPublicKey } from "node:crypto";
import { writeFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
const id = Buffer.from([1, 2, 3, 4, 5, 6, 7, 8]);
const seed = Buffer.alloc(32, 7);
const pkcs8 = Buffer.concat([Buffer.from("302e020100300506032b657004220420", "hex"), seed]);
const pub = createPublicKey(createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" })).export({ format: "der", type: "spki" }).subarray(-32);
console.log("public key:", Buffer.concat([Buffer.from("Ed"), id, pub]).toString("base64"));
writeFileSync("SHA256SUMS", "0000000000000000000000000000000000000000000000000000000000000000  Tapline-9.9.9-x64.msi\n");
execFileSync("node", ["../../tools/sign-release.mjs", "SHA256SUMS", "9.9.9"], { input: Buffer.concat([id, seed]) });
