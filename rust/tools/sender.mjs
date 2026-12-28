// A simulated AirPlay sender, to test the receiver without an iPhone. It shares no code with it.
// Needs Node.js 20 or newer:
//
//   node sender.mjs [--host 127.0.0.1] [--port 5000] [--airplay1] [--seconds 10] [--lose 0] [--password X] [--pause 40 [--still | --leave]]
//                   [--no-skip] [--fast] [--quiet] [--home] [--relay] [--screen] [--old-screen] [--app-video]
//                   [--queue [--form 1]] [--stream FOLDER [--serve 5099]]
//
// AirPlay 2: transient pairing, encrypted control channel, a buffered ALAC stream, a song with a
// cover, a pause, a skip to another song (new timeline) and the end. AirPlay 1: RTP over UDP, with
// answers to requests for lost packets (`--lose N`: every Nth packet gets lost at first).
// The tone: 440 Hz, then 660 Hz for the second song.
// `--home`: what the Home app does. The receiver ("Allow adding to Apple Home" is on) is added to a home,
// a device of the home plays, and the receiver is removed again.
// `--relay`: another device sees and controls what plays ("Other Apple devices" is on).
// For the receivers of the video experiment (TaplineService --video-test); their log tells what they understood:
// `--screen`: mirrors a screen the AirPlay 2 way: a stream of type 110 with encrypted frames, and its sound.
// The picture is a real one: coloured bars and a white square which moves; it's turned after half of the time.
// `--shapes`: instead of that the pictures of a phone which plays an upright video, each for some seconds: see SHAPES.
// `--opening`: a phone which opens photos and videos, one after the other: see OPENING.
//   `--steps 1,3`: only the entries from 1 on and before 3 of that list, or of SHAPES.
// `--told`: the headers say where in the picture the video is.
// `--flash`: with `--stream`, the picture is white while there is a tone (the first tenth of each second).
// `--wrong-time MS`: every 10th signal for the time of the sound is off by this much; `--time-jump MS`: all of
// them after half of the time; `--late-time MS`: they are stamped as if on time, but sent up to this much later.
// `--until-ended`, with `--screen` or `--queue --stream`: somebody at the PC has to end it, within `--seconds` (close the
// window, or "Stop video"). With a screen the receiver has to hang up in order, and to take a new screen at once; a
// video alone is told as stopped, and its connection stays. `--with-video`: the video of an app begins out of the
// mirroring after 3 seconds (`--video-at`), on the same connection (`--stream`). `--stop-after N`: the phone stops it N seconds after
// it has begun, and sends no pictures of its screen after that.
// `--broken`: every 10th frame is damaged. `--burst`: all frames of a second at once.
// `--old-screen`: the same as to an old Apple TV: the old pairing, NTP, AES. (The receiver can't be checked
// for the FairPlay key: that takes an Apple device. So it doesn't decrypt this one.)
// `--app-video`: what YouTube is known to do: a reverse connection, /play and the playlists.
// `--queue`: the same with the play queue: a stream of type 130, the commands of iOS on the encrypted
// connection, and the playlists on the event channel. `--form N`: answers only the Nth way to ask for them.
// `--stream FOLDER`: a video made by the example "test-stream" of tapline-screen.
//   With `--queue` it's really played, as YouTube's are: the playlists on the phone, the parts from a small server
//   here (`--serve`: its port), so the receiver needs it as its last argument:
//   TaplineService --video-test FOLDER SECONDS http://127.0.0.1:5099
//   (`--insert-first`: a change of the quality in the other order; `--location URL`: another one, from the
//   internet; `--watch SECONDS` and `--pause SECONDS`: longer)
//   `--speed 50,60:2,120:50`: Mbit/s of that server, here with changes after 60 and 120 seconds; `--delay MS`:
//   before each answer. `--only-watch`: nothing else than `--watch`, `--jump SECONDS` or
//   `--pause SECONDS` after half of it.
//   With `--screen` its sound (frames.aac) goes with the picture; without it that is silence.

import {
    createCipheriv, createDecipheriv, createHash, createPublicKey, diffieHellman, generateKeyPairSync, hkdfSync, randomBytes, sign, verify,
} from "node:crypto";
import { createSocket } from "node:dgram";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { createConnection } from "node:net";
import { basename, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

const args = process.argv.slice(2);
const has = (name) => args.includes(name);
const option = (name, value) => (has(name) ? args[args.indexOf(name) + 1] : value);
const HOST = option("--host", "127.0.0.1");
/** seconds; AirPlay 2 only */
const PAUSE = Number(option("--pause", "0"));
const PORT = Number(option("--port", 5000));
const SECONDS = Number(option("--seconds", 10));
const LOSE = Number(option("--lose", 0));
const STREAM = option("--stream");
const print = has("--quiet") ? () => {} : console.log;
const FRAMES = 352;
const RATE = 44100;

function check(ok, what) {
    if (!ok) throw new Error(what);
}

// --- binary property lists ---

function plist(value) {
    const objects = [];
    const add = (value) => {
        const index = objects.push(null) - 1;
        const head = (kind, count) =>
            count < 15
                ? Buffer.from([(kind << 4) | count])
                : Buffer.from([(kind << 4) | 15, 0x12, count >>> 24, (count >> 16) & 255, (count >> 8) & 255, count & 255]);
        const refs = (list) => Buffer.from(list.flatMap((i) => [i >> 8, i & 255]));
        let data;
        if (typeof value === "boolean") data = Buffer.from([value ? 9 : 8]);
        else if (typeof value === "number" || typeof value === "bigint") {
            data = Buffer.alloc(9, 0x13);
            data.writeBigInt64BE(BigInt.asIntN(64, BigInt(value)), 1);
        } else if (Buffer.isBuffer(value)) data = Buffer.concat([head(4, value.length), value]);
        else if (typeof value === "string") data = Buffer.concat([head(5, value.length), Buffer.from(value, "latin1")]);
        else if (Array.isArray(value)) data = Buffer.concat([head(10, value.length), refs(value.map(add))]);
        else {
            const keys = Object.keys(value);
            data = Buffer.concat([head(13, keys.length), refs(keys.map(add)), refs(Object.values(value).map(add))]);
        }
        objects[index] = data;
        return index;
    };
    add(value);
    const parts = [Buffer.from("bplist00")];
    const table = Buffer.alloc(objects.length * 4);
    let at = 8;
    objects.forEach((data, i) => {
        table.writeUInt32BE(at, i * 4);
        parts.push(data);
        at += data.length;
    });
    const trailer = Buffer.alloc(32);
    trailer[6] = 4;
    trailer[7] = 2;
    trailer.writeBigUInt64BE(BigInt(objects.length), 8);
    trailer.writeBigUInt64BE(BigInt(at), 24);
    return Buffer.concat([...parts, table, trailer]);
}

function parsePlist(data) {
    check(data.toString("latin1", 0, 8) === "bplist00", "no binary property list");
    const number = (at, size) => {
        let n = 0n;
        for (const byte of data.subarray(at, at + size)) n = (n << 8n) | BigInt(byte);
        return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n;
    };
    const end = data.length - 32;
    const [offsetSize, refSize, table] = [data[end + 6], data[end + 7], number(end + 24, 8)];
    const read = (index) => {
        let at = number(table + index * offsetSize, offsetSize);
        const [kind, low] = [data[at] >> 4, data[at] & 15];
        at++;
        if (kind === 0) return low === 9 ? true : low === 8 ? false : null;
        if (kind === 1) return number(at, 1 << low);
        if (kind === 2) return low === 3 ? data.readDoubleBE(at) : data.readFloatBE(at);
        let count = low;
        if (low === 15) {
            const size = 1 << (data[at] & 15);
            count = number(at + 1, size);
            at += 1 + size;
        }
        const ref = (i) => read(number(at + i * refSize, refSize));
        if (kind === 4) return data.subarray(at, at + count);
        if (kind === 5) return data.toString("latin1", at, at + count);
        if (kind === 6) return Buffer.from(data.subarray(at, at + count * 2)).swap16().toString("utf16le");
        if (kind === 10) return Array.from({ length: count }, (_, i) => ref(i));
        if (kind === 13) return Object.fromEntries(Array.from({ length: count }, (_, i) => [ref(i), ref(count + i)]));
        throw new Error(`property list object ${kind}`);
    };
    return read(number(end + 16, 8));
}

// --- encryption ---

const counterNonce = (n) => {
    const nonce = Buffer.alloc(12);
    nonce.writeBigUInt64LE(BigInt(n), 4);
    return nonce;
};

function seal(key, nonce, data, aad) {
    const cipher = createCipheriv("chacha20-poly1305", key, nonce, { authTagLength: 16 });
    cipher.setAAD(aad, { plaintextLength: data.length });
    return Buffer.concat([cipher.update(data), cipher.final(), cipher.getAuthTag()]);
}

function open(key, nonce, data, aad) {
    const cipher = createDecipheriv("chacha20-poly1305", key, nonce, { authTagLength: 16 });
    cipher.setAAD(aad, { plaintextLength: data.length - 16 });
    cipher.setAuthTag(data.subarray(-16));
    return Buffer.concat([cipher.update(data.subarray(0, -16)), cipher.final()]);
}

const sha = (...parts) => createHash("sha512").update(Buffer.concat(parts)).digest();
const toNumber = (buffer) => BigInt(`0x${buffer.toString("hex")}`);
const toBuffer = (n, size = 0) => {
    const hex = n.toString(16);
    return Buffer.from(hex.padStart(Math.max(size * 2, hex.length + (hex.length % 2)), "0"), "hex");
};
const power = (base, exponent, modulus) => {
    let result = 1n;
    for (base %= modulus; exponent > 0n; exponent >>= 1n, base = (base * base) % modulus) {
        if (exponent & 1n) result = (result * base) % modulus;
    }
    return result;
};
// the 3072 bit group of RFC 3526, as SRP uses it
const N = BigInt(
    "0xFFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);

const tlv = (...items) =>
    Buffer.concat(
        items.flatMap(([type, value]) => {
            const parts = [];
            for (let i = 0; i === 0 || i < value.length; i += 255) {
                const part = value.subarray(i, i + 255);
                parts.push(Buffer.from([type, part.length]), part);
            }
            return parts;
        }),
    );

function parseTlv(data) {
    const result = {};
    for (let i = 0; i < data.length; i += 2 + data[i + 1]) {
        const part = data.subarray(i + 2, i + 2 + data[i + 1]);
        result[data[i]] = Buffer.concat([result[data[i]] ?? Buffer.alloc(0), part]);
    }
    return result;
}

// --- the control connection ---

const connect = (port) =>
    new Promise((resolve, reject) => {
        const socket = createConnection({ host: HOST, port }, () => resolve(socket));
        socket.once("error", reject);
        socket.setNoDelay();
    });

class Rtsp {
    #raw = Buffer.alloc(0);
    #plain = Buffer.alloc(0);
    #cseq = 0;
    #sent = 0;
    #received = 0;
    #wake = () => {};
    #last = Promise.resolve();
    keys;

    static async open() {
        const rtsp = new Rtsp();
        rtsp.socket = await connect(PORT);
        rtsp.socket.on("data", (data) => {
            rtsp.#raw = Buffer.concat([rtsp.#raw, data]);
            rtsp.#wake();
        });
        rtsp.socket.on("error", (e) => (rtsp.failure = e.code));
        rtsp.socket.on("end", () => (rtsp.isEnded = true));
        rtsp.socket.on("close", () => ((rtsp.closed = performance.now()), rtsp.#wake()));
        return rtsp;
    }

    #decrypt() {
        if (!this.keys) {
            this.#plain = Buffer.concat([this.#plain, this.#raw]);
            this.#raw = Buffer.alloc(0);
        }
        while (this.keys && this.#raw.length >= 2 && this.#raw.length >= this.#raw.readUInt16LE(0) + 18) {
            const size = this.#raw.readUInt16LE(0) + 18;
            const nonce = counterNonce(this.#received++);
            const part = open(this.keys.read, nonce, this.#raw.subarray(2, size), this.#raw.subarray(0, 2));
            this.#plain = Buffer.concat([this.#plain, part]);
            this.#raw = this.#raw.subarray(size);
        }
    }

    /** One request at a time. */
    request(...args) {
        const answer = this.#last.then(() => this.#request(...args));
        this.#last = answer.catch(() => {});
        return answer;
    }

    /** What an iPhone sends every 2 s as long as it's connected. */
    signsOfLife() {
        const timer = setInterval(() => this.request("POST", "/feedback").catch(() => clearInterval(timer)), 2000);
        this.socket.on("close", () => clearInterval(timer));
    }

    async #request(method, path, { body = Buffer.alloc(0), type, headers = {}, expect = 200, protocol = "RTSP/1.0" } = {}) {
        const lines = [
            `${method} ${path} ${protocol}`,
            `CSeq: ${++this.#cseq}`,
            "User-Agent: AirPlay/550.10",
            "DACP-ID: 1A2B3C4D5E6F7788",
            "Active-Remote: 12345",
            ...Object.entries(headers).map(([name, value]) => `${name}: ${value}`),
            ...(type ? [`Content-Type: ${type}`] : []),
            `Content-Length: ${body.length}`,
        ];
        let data = Buffer.concat([Buffer.from(`${lines.join("\r\n")}\r\n\r\n`), body]);
        if (this.keys) {
            const parts = [];
            for (let i = 0; i < data.length; i += 1024) {
                const part = data.subarray(i, i + 1024);
                const size = Buffer.from([part.length & 255, part.length >> 8]);
                parts.push(size, seal(this.keys.write, counterNonce(this.#sent++), part, size));
            }
            data = Buffer.concat(parts);
        }
        this.socket.write(data);
        const timeout = Date.now() + 10_000;
        for (;;) {
            this.#decrypt();
            const end = this.#plain.indexOf("\r\n\r\n");
            if (end >= 0) {
                const [status, ...rest] = this.#plain.toString("latin1", 0, end).split("\r\n");
                const answers = Object.fromEntries(
                    rest.map((line) => [line.slice(0, line.indexOf(":")).toLowerCase(), line.slice(line.indexOf(":") + 1).trim()]),
                );
                const size = Number(answers["content-length"] ?? 0);
                if (this.#plain.length >= end + 4 + size) {
                    const body = this.#plain.subarray(end + 4, end + 4 + size);
                    this.#plain = this.#plain.subarray(end + 4 + size);
                    const code = Number(status.split(" ")[1]);
                    print(`  ${method} ${path} -> ${code}`);
                    check(code === expect, `${method} ${path}: ${status}`);
                    check(answers.cseq === String(this.#cseq), "another CSeq");
                    return { headers: answers, body };
                }
            }
            check(!this.closed, "the receiver closed the connection");
            check(Date.now() < timeout, `no answer to ${method} ${path}`);
            await new Promise((resolve) => {
                this.#wake = resolve;
                setTimeout(resolve, 500).unref();
            });
        }
    }

    async plist(method, value, path = "rtsp://127.0.0.1/1") {
        const { body } = await this.request(method, path, { body: plist(value), type: "application/x-apple-binary-plist" });
        return body.length ? parsePlist(body) : undefined;
    }
}

async function pair(rtsp) {
    const post = async (...items) =>
        parseTlv((await rtsp.request("POST", "/pair-setup", { body: tlv(...items), type: "application/octet-stream" })).body);
    const { 2: salt, 3: B } = await post([6, Buffer.from([1])], [0, Buffer.from([0])], [19, Buffer.from([0x10])]);
    const a = toNumber(randomBytes(32));
    const A = toBuffer(power(5n, a, N));
    const pad = (value) => Buffer.concat([Buffer.alloc(384 - value.length), value]);
    const g = Buffer.from([5]);
    const k = toNumber(sha(toBuffer(N), pad(g)));
    const u = toNumber(sha(pad(A), pad(B)));
    const x = toNumber(sha(salt, sha(Buffer.from(`Pair-Setup:${option("--password", "3939")}`))));
    const base = (((toNumber(B) - k * power(5n, x, N)) % N) + N) % N;
    const K = sha(toBuffer(power(base, a + u * x, N)));
    const mixed = sha(toBuffer(N)).map((byte, i) => byte ^ sha(g)[i]);
    const proof = sha(mixed, sha(Buffer.from("Pair-Setup")), salt, A, B, K);
    const answer = await post([6, Buffer.from([3])], [3, A], [4, proof]);
    check(!answer[7], `pairing error ${answer[7]?.[0]}`);
    check(answer[4]?.equals(sha(A, proof, K)), "the receiver's proof is wrong");
    rtsp.secret = K;
    const key = (info) => Buffer.from(hkdfSync("sha512", K, "Control-Salt", info, 32));
    rtsp.keys = { write: key("Control-Write-Encryption-Key"), read: key("Control-Read-Encryption-Key") };
}

// --- the event channel ---

/** Takes the commands of the receiver and answers them. */
class Events {
    #raw = Buffer.alloc(0);
    #plain = Buffer.alloc(0);
    #received = 0;
    #sent = 0;
    commands = [];

    static async open(port, secret) {
        const events = new Events();
        const key = (info) => Buffer.from(hkdfSync("sha512", secret, "Events-Salt", info, 32));
        const [read, write] = [key("Events-Write-Encryption-Key"), key("Events-Read-Encryption-Key")];
        events.socket = await connect(port);
        events.socket.on("error", () => {});
        events.socket.on("data", (data) => {
            events.#raw = Buffer.concat([events.#raw, data]);
            while (events.#raw.length >= 2 && events.#raw.length >= events.#raw.readUInt16LE(0) + 18) {
                const size = events.#raw.readUInt16LE(0) + 18;
                const part = open(read, counterNonce(events.#received++), events.#raw.subarray(2, size), events.#raw.subarray(0, 2));
                events.#plain = Buffer.concat([events.#plain, part]);
                events.#raw = events.#raw.subarray(size);
            }
            for (;;) {
                const end = events.#plain.indexOf("\r\n\r\n");
                const head = events.#plain.toString("latin1", 0, Math.max(end, 0));
                const next = end + 4 + Number(/content-length: (\d+)/i.exec(head)?.[1]);
                if (end < 0 || events.#plain.length < next) return;
                const stream = Number(/x-apple-streamid: (\d+)/i.exec(head)?.[1] ?? 0);
                const body = events.#plain.subarray(end + 4, next);
                const isXml = body.toString("latin1", 0, 5) === "<?xml";
                events.commands.push({ stream, ...(isXml ? { xml: body.toString() } : parsePlist(body)) });
                events.#plain = events.#plain.subarray(next);
                const answer = Buffer.from("RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
                const size = Buffer.from([answer.length, 0]);
                events.socket.write(Buffer.concat([size, seal(write, counterNonce(events.#sent++), answer, size)]));
            }
        });
        return events;
    }

    async next() {
        const patience = has("--until-ended") ? Number(option("--seconds", 0)) : 0;
        const tries = 100 + 20 * (patience + Number(option("--watch", 0)) + Number(option("--pause", 0)));
        // (it keeps the program alive only as long as there is a connection)
        for (let i = 0; i < tries && !this.commands.length; i++) await sleep(50, undefined, { ref: false });
        check(this.commands.length, "the receiver sent nothing on the event channel");
        return this.commands.shift();
    }
}

const RELAY = 1 << 11;

/** `rtsp`, `events`: of the sender that plays. Returns what to do when it has ended. */
async function secondDevice(rtsp, events) {
    const relays = async () => (Number(parsePlist((await rtsp.request("GET", "/info")).body).statusFlags) & RELAY) !== 0;
    check(await relays(), "the receiver doesn't offer to relay");
    const post = (rtsp, stream, data) =>
        rtsp.request("POST", "/command", {
            body: plist({ params: { data } }), type: "application/x-apple-binary-plist", headers: { "X-Apple-StreamID": stream },
        });
    const other = await Rtsp.open();
    await pair(other);
    const { eventPort } = await other.plist("SETUP", { timingProtocol: "None", isRemoteControlOnly: true });
    const otherEvents = await Events.open(eventPort, other.secret);
    const { streams } = await other.plist("SETUP", { streams: [{ type: 130 }] });
    await other.request("RECORD", "rtsp://127.0.0.1/1");
    await sleep(300);
    // (larger than a block of the encryption)
    const [question, answer] = [randomBytes(3000), randomBytes(200_000)];
    await post(other, streams[0].streamID, question);
    const create = await events.next();
    check(create.type === "remoteConrolSessionCreate", "no session was asked for");
    const asked = await events.next();
    check(asked.stream === Number(create.streamID) && asked.params.data.equals(question), "the question got changed");
    await post(rtsp, asked.stream, answer);
    const answered = await otherEvents.next();
    check(answered.stream === Number(streams[0].streamID) && answered.params.data.equals(answer), "the answer got changed");
    print("  messages go both ways");
    return async () => {
        for (let i = 0; i < 40 && !other.closed; i++) await sleep(50);
        check(other.closed, "the other device is still connected after the end");
        print("  the other device was disconnected at the end");
    };
}

// --- Apple Home ---

const rawKey = (key) => key.export({ format: "der", type: "spki" }).subarray(-32);
const publicKey = (raw, prefix) => createPublicKey({ key: Buffer.concat([Buffer.from(prefix, "hex"), raw]), format: "der", type: "spki" });

/** A device which manages homes, with its long-term key. */
function controller(id) {
    const { publicKey, privateKey } = generateKeyPairSync("ed25519");
    return { id: Buffer.from(id), key: rawKey(publicKey), privateKey };
}

/** An encrypted connection by the long-term keys. */
async function pairVerify(rtsp, device, receiver) {
    const post = async (...items) =>
        parseTlv((await rtsp.request("POST", "/pair-verify", { body: tlv(...items), type: "application/octet-stream" })).body);
    const own = generateKeyPairSync("x25519");
    const ownKey = rawKey(own.publicKey);
    const { 3: theirKey, 5: encrypted } = await post([6, Buffer.from([1])], [3, ownKey]);
    const shared = diffieHellman({ privateKey: own.privateKey, publicKey: publicKey(theirKey, "302a300506032b656e032100") });
    const key = Buffer.from(hkdfSync("sha512", shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info", 32));
    const label = (text) => Buffer.concat([Buffer.alloc(4), Buffer.from(text)]);
    const proof = parseTlv(open(key, label("PV-Msg02"), encrypted, Buffer.alloc(0)));
    check(proof[1].toString() === receiver.Identifier, "the receiver has another id than in /configure");
    const signed = Buffer.concat([theirKey, proof[1], ownKey]);
    check(verify(null, signed, publicKey(receiver.PublicKey, "302a300506032b6570032100"), proof[10]), "the receiver's signature is wrong");
    const signature = sign(null, Buffer.concat([ownKey, device.id, theirKey]), device.privateKey);
    const answer = await post(
        [6, Buffer.from([3])],
        [5, seal(key, label("PV-Msg03"), tlv([1, device.id], [10, signature]), Buffer.alloc(0))],
    );
    if (answer[7]) return false;
    const control = (info) => Buffer.from(hkdfSync("sha512", shared, "Control-Salt", info, 32));
    rtsp.keys = { write: control("Control-Write-Encryption-Key"), read: control("Control-Read-Encryption-Key") };
    return true;
}

const IN_HOME = 1 << 10;

async function appleHome() {
    const ask = async (rtsp, path, ...items) =>
        parseTlv((await rtsp.request("POST", path, { body: tlv([6, Buffer.from([1])], ...items), type: "application/octet-stream" })).body);
    const entry = (device, admin) => [[1, device.id], [3, device.key], [11, Buffer.from([admin])]];
    const inHome = async (rtsp) => (Number(parsePlist((await rtsp.request("GET", "/info")).body).statusFlags) & IN_HOME) !== 0;
    const [owner, guest] = [controller("owner-0001"), controller("guest-0002")];

    const first = await Rtsp.open();
    const info = parsePlist((await first.request("GET", "/info")).body);
    check((BigInt(info.features) >> 46n) & 1n, "\"Allow adding to Apple Home\" is off");
    check(!(await inHome(first)), "the receiver is in a home already");
    await pair(first);
    const receiver = await first.plist("POST", { ConfigurationDictionary: {} }, "/configure");
    check(!(await ask(first, "/pair-add", ...entry(owner, 1)))[7], "the receiver refused to be added");
    check(!(await ask(first, "/pair-list"))[7], "who has just added itself can't see the home");
    check(await inHome(first), "the receiver doesn't say that it's in a home");

    const stranger = await Rtsp.open();
    await pair(stranger);
    check((await ask(stranger, "/pair-add", ...entry(guest, 1)))[7], "a stranger could add a device to the home");
    check((await ask(stranger, "/pair-list"))[7], "a stranger could see the home");
    stranger.socket.destroy();

    const admin = await Rtsp.open();
    check(await pairVerify(admin, owner, receiver), "the receiver doesn't know the owner any more");
    check(!(await ask(admin, "/pair-add", ...entry(guest, 0)))[7], "the owner couldn't add a guest");
    const list = (await admin.request("POST", "/pair-list", { body: tlv([6, Buffer.from([1])]) })).body;
    check(list.includes(owner.id) && list.includes(guest.key), "the list of the home is incomplete");
    const visitor = await Rtsp.open();
    check(await pairVerify(visitor, guest, receiver), "the receiver doesn't know the guest");
    check((await ask(visitor, "/pair-remove", [1, owner.id]))[7], "a guest could remove the owner");
    visitor.socket.destroy();
    const impostor = await Rtsp.open();
    check(!(await pairVerify(impostor, { ...controller("x"), id: owner.id }, receiver)), "a wrong signature was accepted");
    impostor.socket.destroy();

    print("  a device of the home plays");
    await airplay2((rtsp) => pairVerify(rtsp, guest, receiver));

    check(!(await ask(admin, "/pair-remove", [1, guest.id]))[7], "the guest couldn't be removed");
    await admin.plist("POST", { ConfigurationDictionary: { Enable_HK_Access_Control: false } }, "/configure");
    check(!(await inHome(admin)), "the receiver is still in the home");
    for (const rtsp of [first, admin]) rtsp.socket.destroy();
}

// --- the songs ---

/** A stereo ALAC frame which isn't compressed. */
function alac(n, frequency) {
    const out = Buffer.alloc(3 + FRAMES * 4 + 1);
    let [bits, count, at] = [0, 0, 0];
    const put = (value, size) => {
        for (let i = size - 1; i >= 0; i--) {
            bits = (bits << 1) | ((value >> i) & 1);
            if (++count === 8) {
                out[at++] = bits;
                [bits, count] = [0, 0];
            }
        }
    };
    put(1, 3); // a pair of channels
    put(0, 16);
    put(1, 4); // no size, no extra bytes, not compressed
    for (let i = 0; i < FRAMES; i++) {
        const sample = Math.round(8000 * Math.sin((2 * Math.PI * frequency * (n * FRAMES + i)) / RATE)) & 0xffff;
        put(sample, 16);
        put(sample, 16);
    }
    put(7, 3);
    while (count) put(0, 1);
    return out.subarray(0, at);
}

function dmap(title, artist, album) {
    const item = (code, value) => {
        const size = Buffer.alloc(4);
        size.writeUInt32BE(value.length);
        return Buffer.concat([Buffer.from(code), size, value]);
    };
    const text = (code, value) => item(code, Buffer.from(value));
    return item("mlit", Buffer.concat([text("minm", title), text("asar", artist), text("asal", album)]));
}

const PNG = Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    "base64",
);

/** Also the volume, as they come together. */
async function describe(rtsp, title, start, seconds, volume) {
    const path = "rtsp://127.0.0.1/1";
    const headers = { "RTP-Info": `rtptime=${start}` };
    const set = (type, body) => rtsp.request("SET_PARAMETER", path, { type, headers, body: Buffer.from(body) });
    await set("application/x-dmap-tagged", dmap(title, "Simulated sender", "Tests"));
    await set("image/png", PNG);
    await set("text/parameters", `progress: ${start}/${start}/${(start + seconds * RATE) >>> 0}\r\n`);
    await set("text/parameters", `volume: ${volume.toFixed(6)}\r\n`);
}

// --- AirPlay 2 ---

/** The PTP clock of the sender. It loses the time it sleeps. */
const clock = {
    id: randomBytes(8).readBigUInt64BE() >> 1n,
    offset: 100000 - performance.now() / 1000,
    asleep: null,
    now() { return this.asleep ?? performance.now() / 1000 + this.offset; },
    anchor(ahead) {
        if (!PAUSE) return { networkTimeSecs: 0, networkTimeFrac: 0, networkTimeTimelineID: 0 };
        const time = this.now() + ahead;
        const secs = Math.floor(time);
        return {
            networkTimeSecs: secs,
            networkTimeFrac: BigInt(Math.floor((time - secs) * 2 ** 31)) << 32n,
            networkTimeTimelineID: this.id,
        };
    },
    run() {
        if (!PAUSE) return;
        this.socket = createSocket(HOST.includes(":") ? "udp6" : "udp4");
        let seq = 0;
        this.timer = setInterval(() => {
            if (this.asleep !== null && !this.still) return;
            const time = this.now();
            const message = Buffer.alloc(44);
            message.set([0x10, 2, 0, 44]);
            message.writeBigUInt64BE(this.id, 20);
            message.writeUInt16BE(seq++ & 0xffff, 30);
            message.writeUIntBE(Math.floor(time), 34, 6);
            message.writeUInt32BE(Math.floor((time % 1) * 1e9), 40);
            this.socket.send(message, 319, HOST);
        }, 125);
    },
    sleep(still) { this.asleep = this.now(); this.still = still; },
    wake() { this.offset = this.asleep - performance.now() / 1000; this.asleep = null; },
    stop() { clearInterval(this.timer); this.socket.close(); },
};

async function airplay2(connected = pair) {
    const rtsp = await Rtsp.open();
    const info = parsePlist((await rtsp.request("GET", "/info")).body);
    print(`  "${info.name}", features ${BigInt(info.features).toString(16)}`);
    check((BigInt(info.features) >> 40n) & 1n, "no buffered audio or PTP");
    await connected(rtsp);
    const { eventPort } = await rtsp.plist("SETUP", {
        timingProtocol: "PTP", groupUUID: "A-B", isMultiSelectAirPlay: true, deviceID: "AA:BB:CC:DD:EE:FF",
        sessionUUID: "S-1", senderSupportsRelay: has("--relay"), timingPeerInfo: { Addresses: ["127.0.0.1"], ID: "x" },
    });
    const events = rtsp.secret ? await Events.open(eventPort, rtsp.secret) : { socket: await connect(eventPort) };
    events.socket.on("error", () => {});
    const key = randomBytes(32);
    const { streams } = await rtsp.plist("SETUP", {
        streams: [{
            type: 103, ct: 2, audioFormat: 0x40000, spf: FRAMES, sr: RATE, shk: key, audioMode: "default",
            controlPort: 0, clientID: "x", streamConnectionID: 1, supportsDynamicStreamID: true,
        }],
    });
    const data = await connect(streams[0].dataPort);
    data.on("error", () => {});
    await rtsp.request("RECORD", "rtsp://127.0.0.1/1");
    rtsp.signsOfLife();
    const play = (rate, rtpTime = 0) =>
        rtsp.plist("SETRATEANCHORTIME", rate ? { rate, rtpTime, ...clock.anchor(PAUSE ? 0.4 : 0) } : { rate });
    clock.run();
    const afterwards = has("--relay") ? await secondDevice(rtsp, events) : null;

    let seq = 0;
    /** As an iPhone does: a few seconds ahead, then as fast as it plays. */
    const stream = async (start, seconds, frequency, atOnce = has("--fast")) => {
        const begin = performance.now();
        const count = Math.round((seconds * RATE) / FRAMES);
        for (let n = 0; n < count; n++) {
            const ahead = (n * FRAMES * 1000) / RATE - (performance.now() - begin);
            if (ahead > 3000 && !atOnce) await sleep(50);
            const header = Buffer.alloc(12);
            header.writeUInt32BE((0x80000000 | seq) >>> 0, 0);
            header.writeUInt32BE((start + n * FRAMES) >>> 0, 4);
            header.writeUInt32BE(0xface, 8);
            const nonce = counterNonce(seq++);
            const packet = Buffer.concat([header, seal(key, nonce, alac(n, frequency), header.subarray(4)), nonce.subarray(4)]);
            const size = Buffer.alloc(2);
            size.writeUInt16BE(packet.length + 2);
            if (!data.write(Buffer.concat([size, packet]))) await new Promise((resolve) => data.once("drain", resolve));
        }
        if (!atOnce) await sleep(Math.max(0, seconds * 1000 - (performance.now() - begin)));
        return (start + count * FRAMES) >>> 0;
    };
    if (PAUSE) {
        // an iPhone sends far ahead, then stops; its clock sleeps meanwhile
        const lead = Math.round((SECONDS * RATE) / FRAMES);
        await sleep(1500);
        await play(1, 0);
        const begin = clock.now();
        const sent = stream(0, SECONDS + PAUSE, 440, true);
        await sleep(SECONDS * 1000);
        await play(0);
        const position = Math.round((clock.now() - begin) * RATE);
        print(`  paused at ${position} of ${lead * FRAMES}`);
        await sleep(2000);
        clock.sleep(has("--still"));
        // half a minute later an iPhone ends the stream and stays connected
        if (has("--leave")) {
            await rtsp.plist("TEARDOWN", { streams: [{ type: 103 }] });
            await sleep(PAUSE * 1000);
            print("  leaves");
            clock.stop();
            for (const socket of [data, events.socket, rtsp.socket]) socket.destroy();
            return;
        }
        await sleep(Math.max(0, PAUSE - 2) * 1000);
        clock.wake();
        await play(1, Math.max(0, position - Math.round(0.6 * RATE)));
        print("  resumed");
        await sent;
        await sleep(6000);
        clock.stop();
        await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
        for (const socket of [data, events.socket, rtsp.socket]) socket.destroy();
        return;
    }
    const half = has("--no-skip") ? SECONDS : SECONDS / 2;
    await play(1, 0);
    await describe(rtsp, "First song", 0, half, -10);
    const end = await stream(0, half, 440);
    if (!has("--no-skip")) {
        await play(0);
        await rtsp.plist("FLUSHBUFFERED", { flushUntilSeq: seq, flushUntilTS: end });
        // the timestamps jump by more than 2^31, as iOS does it
        await play(1, 0xc0000000);
        await describe(rtsp, "Second song", 0xc0000000, half, -20);
        await stream(0xc0000000, half, 660);
    }
    await rtsp.plist("TEARDOWN", { streams: [{ type: 103 }] });
    await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
    for (const socket of [data, events.socket, rtsp.socket]) socket.destroy();
    await afterwards?.();
}

// --- AirPlay 1 ---

async function airplay1() {
    const rtsp = await Rtsp.open();
    const path = "rtsp://127.0.0.1/1";
    await rtsp.request("OPTIONS", "*", { headers: { "Apple-Challenge": randomBytes(16).toString("base64").replace(/=+$/, "") } })
        .then(({ headers }) => check(headers["apple-response"], "no Apple-Response"));
    const sdp = [
        "v=0", "o=iTunes 1 0 IN IP4 127.0.0.1", "s=iTunes", "c=IN IP4 127.0.0.1", "t=0 0", "m=audio 0 RTP/AVP 96",
        "a=rtpmap:96 AppleLossless", `a=fmtp:96 ${FRAMES} 0 16 40 10 14 2 255 0 0 ${RATE}`, "",
    ];
    await rtsp.request("ANNOUNCE", path, { body: Buffer.from(sdp.join("\r\n")), type: "application/sdp" });
    const sockets = await Promise.all(
        ["audio", "control", "timing"].map(
            () => new Promise((resolve) => {
                const socket = createSocket(HOST.includes(":") ? "udp6" : "udp4");
                socket.bind(0, () => resolve(socket));
            }),
        ),
    );
    const [audio, control, timing] = sockets;
    const { headers } = await rtsp.request("SETUP", path, {
        headers: {
            Transport: `RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=${control.address().port};timing_port=${timing.address().port}`,
        },
    });
    const port = Number(/server_port=(\d+)/.exec(headers.transport)[1]);
    const controlPort = Number(/control_port=(\d+)/.exec(headers.transport)?.[1] ?? port);
    const sent = new Map();
    let resent = 0;
    const answer = (message, from) => {
        if ((message[1] & 0x7f) !== 0x55) return;
        for (let i = 0; i < message.readUInt16BE(6); i++) {
            const packet = sent.get((message.readUInt16BE(4) + i) & 0xffff);
            if (!packet) continue;
            resent++;
            control.send(Buffer.concat([Buffer.from([0x80, 0xd6, 0, 1]), packet]), from.port, from.address);
        }
    };
    control.on("message", answer);
    audio.on("message", answer);
    await rtsp.request("RECORD", path, { headers: { Range: "npt=0-", "RTP-Info": "seq=100;rtptime=0" } });
    await describe(rtsp, "Older song", 0, SECONDS, -10);
    const begin = performance.now();
    const count = Math.round((SECONDS * RATE) / FRAMES);
    for (let n = 0; n < count; n++) {
        const seq = (100 + n) & 0xffff;
        const header = Buffer.alloc(12);
        header[0] = 0x80;
        header[1] = n ? 0x60 : 0xe0;
        header.writeUInt16BE(seq, 2);
        header.writeUInt32BE(n * FRAMES, 4);
        const packet = Buffer.concat([header, alac(n, 440)]);
        sent.set(seq, packet);
        sent.delete((seq - 1000) & 0xffff);
        if (!LOSE || n % LOSE !== LOSE - 1) audio.send(packet, port, HOST);
        const ahead = (n * FRAMES * 1000) / RATE - (performance.now() - begin);
        if (ahead > 5) await sleep(ahead);
    }
    await sleep(300);
    print(`  sent again: ${resent} (control port ${controlPort})`);
    check(!LOSE || resent > 0, "no packet was asked for again");
    await rtsp.request("FLUSH", path, { headers: { "RTP-Info": `seq=${(100 + count) & 0xffff};rtptime=${count * FRAMES}` } });
    await rtsp.request("TEARDOWN", path);
    sockets.forEach((socket) => socket.close());
    rtsp.socket.destroy();
}

// --- a screen, and the video of apps ---

/** Seconds, the size of the picture, and what's in it: areas in blocks of 16 (left, top, right, bottom). */
const VIDEO = [27, 0, 53, 45];
const SHAPES = [
    [2, 320, 640],
    // the phone begins to play an upright video: a dark beginning with a title, the video, a dark scene
    [2, 1280, 720, [30, 20, 50, 23]],
    [3, 1280, 720, VIDEO],
    [2, 1280, 720],
    [2, 1280, 720, VIDEO],
    // a button in the bars
    [2, 1280, 720, VIDEO, [4, 4, 8, 6]],
    [3, 1280, 720, VIDEO],
    // a film, a wide video, and the phone again
    [3, 1280, 720, [0, 6, 80, 39]],
    [2, 1280, 720, [0, 0, 80, 45]],
    [2, 640, 320],
];

/** The same, each with the phone's own screen before it: the window must never be wide while something upright opens. */
const PHONE = [1.5, 320, 640];
const OPENING = [
    // an upright video after two black pictures, a wide video, and one that is black for longer than the receiver waits
    PHONE, [2 / 30, 1280, 720], [2, 1280, 720, VIDEO],
    PHONE, [2, 1280, 720, [0, 0, 80, 45]],
    PHONE, [1.5, 1280, 720], [1.5, 1280, 720, VIDEO],
    // an upright photo: one black picture and one with it, then nothing
    PHONE, [1 / 30, 1280, 720], [2, 1280, 720, "still", VIDEO],
    // an upright one that grows
    PHONE, ...[3, 6, 9].map((n) => [2 / 30, 1280, 720, [40 - n, 0, 40 + n, 45]]), [2, 1280, 720, VIDEO],
    PHONE,
];

function screenHeader(size, kind, flags, option, part) {
    const header = Buffer.alloc(128);
    header.writeUInt32LE(size, 0);
    if (kind === 0) header.writeBigUInt64LE(phoneTime(false), 8);
    header.set([kind, flags, option], 4);
    for (const at of [16, 40, 56]) {
        header.writeFloatLE(1920, at);
        header.writeFloatLE(1080, at + 4);
    }
    (part ?? []).forEach((side, i) => header.writeFloatLE(side, 48 + 4 * i));
    return header;
}

/** Bits, for the headers of H.264. */
class Bits {
    text = "";
    u(size, value) { this.text += value.toString(2).padStart(size, "0"); return this; }
    ue(value) { const bits = (value + 1).toString(2); this.text += "0".repeat(bits.length - 1) + bits; return this; }
    /** With the bit that ends a unit, or with zeros up to a whole byte. */
    bytes(isEnd) {
        const text = this.text + (isEnd ? "1" : "");
        const whole = text.padEnd(Math.ceil(text.length / 8) * 8, "0");
        return Buffer.from(whole.match(/.{8}/g).map((bits) => parseInt(bits, 2)));
    }
}

/** An encoder for pictures without compression (I_PCM), H.264 Baseline. Sides: multiples of 16. */
class Picture {
    constructor(width, height) {
        Object.assign(this, { width, height, n: 0 });
        const across = width / 16;
        const down = height / 16;
        const sps = new Bits().u(8, 66).u(8, 0xc0).u(8, 40).ue(0).ue(0).ue(2).ue(1).u(1, 0).ue(across - 1).ue(down - 1).u(4, 0b1100);
        const pps = new Bits().ue(0).ue(0).u(2, 0).ue(0).ue(0).ue(0).u(3, 0).ue(0).ue(0).ue(0).u(3, 0);
        const [first, second] = [Buffer.concat([Buffer.from([0x67]), sps.bytes(true)]), Buffer.concat([Buffer.from([0x68]), pps.bytes(true)])];
        this.avcc = Buffer.concat([
            Buffer.from([1, first[1], first[2], first[3], 0xff, 0xe1, 0, first.length]), first, Buffer.from([1, 0, second.length]), second,
        ]);
    }

    /** The next frame, with its length in front. */
    frame(isKey) {
        const { width, height } = this;
        this.n = isKey ? 0 : this.n + 1;
        const slice = new Bits().ue(0).ue(7).ue(0).u(4, this.n % 16);
        if (isKey) slice.ue(this.keys = ((this.keys ?? 0) + 1) % 2).u(2, 0);
        else slice.u(1, 0);
        // (the first block follows its type in the same bits)
        const head = slice.ue(0).ue(25).bytes(false);
        const parts = [Buffer.from([isKey ? 0x65 : 0x61]), head];
        // brightness, Cb, Cr: white, yellow, cyan, green, magenta, red, blue, black
        const bars = [[235, 128, 128], [210, 16, 146], [170, 166, 16], [145, 54, 34], [106, 202, 222], [81, 90, 240], [41, 240, 110], [16, 128, 128]];
        const at = (this.shown = (this.shown ?? -1) + 1) * 4 % (width - 64);
        for (let y = 0; y < height; y += 16) {
            for (let x = 0; x < width; x += 16) {
                if (x || y) parts.push(Buffer.from([0x0d, 0x00]));
                const isSquare = x + 16 > at && x < at + 64 && y >= height / 2 && y < height / 2 + 64;
                const isIn = (area) => x >= area[0] * 16 && y >= area[1] * 16 && x < area[2] * 16 && y < area[3] * 16;
                const isDark = this.areas && !this.areas.some(isIn);
                const [light, blue, red] = isDark ? [17, 128, 128] : isSquare || this.isWhite ? [235, 128, 128] : bars[Math.floor((x * 8) / width)];
                const block = Buffer.alloc(384, light);
                block.fill(blue, 256, 320);
                block.fill(red, 320);
                parts.push(block);
            }
        }
        parts.push(Buffer.from([0x80]));
        const unit = Buffer.concat(parts);
        const length = Buffer.alloc(4);
        length.writeUInt32BE(unit.length);
        return Buffer.concat([length, unit]);
    }
}

/** The time of an iPhone: since its start, and with the years from 1900 to 1970 in some of its packets. */
const phoneTime = (from1900) =>
    (process.hrtime.bigint() << 32n) / 1_000_000_000n + (from1900 ? 2_208_988_800n << 32n : 0n);

/** Answers the receiver's questions for the time. */
async function clockPort() {
    const socket = createSocket("udp4");
    socket.answers = 0;
    socket.on("message", (request, { address, port }) => {
        if (request.length !== 32 || (request[1] & 0x7f) !== 0x52) return;
        const reply = Buffer.alloc(32);
        reply.set([0x80, 0xd3, 0, 7]);
        request.copy(reply, 8, 24, 32);
        reply.writeBigUInt64BE(phoneTime(true), 16);
        reply.writeBigUInt64BE(phoneTime(true), 24);
        socket.answers++;
        socket.send(reply, port, address);
    });
    await new Promise((resolve) => socket.bind(0, HOST, resolve));
    return socket;
}

/** When the sound of a screen began. */
let soundBegin;

/** The sound of a screen as iOS 27 sends it: AAC, no key in the SETUP, every packet three times. */
async function sendSound({ dataPort, controlPort }, key, isOver) {
    const socket = createSocket("udp4");
    const frames = [];
    const file = STREAM ? await readFile(join(STREAM, "frames.aac")) : Buffer.alloc(0);
    for (let at = 0; at + 4 <= file.length; ) {
        const size = file.readUInt32BE(at);
        frames.push(file.subarray(at + 4, at + 4 + size));
        at += 4 + size;
    }
    // (silence, in stereo)
    if (!frames.length) frames.push(Buffer.from([0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c]));
    const start = randomBytes(4).readUInt32BE();
    const begin = soundBegin = performance.now();
    if (has("--flash")) console.log(`  the first tone is due at ${Number(process.hrtime.bigint() / 1000n) / 1000 + 7497 / 44.1} ms`);
    // which sample is due now: the sender is 7497 ahead. (On a busy PC "now" may be later than planned.)
    const sendTime = (count) => {
        const isWrong = count % 10 === 9;
        const isAfterJump = performance.now() - begin > SECONDS * 500;
        const error = (isWrong ? option("--wrong-time", 0) : 0) - -(isAfterJump ? option("--time-jump", 0) : 0)
            - -(Math.random() * option("--late-time", 0));
        const time = phoneTime(true) + BigInt(Math.round(error * 2 ** 32 / 1000));
        const ahead = (start + Math.round(((performance.now() - begin) * RATE) / 1000)) >>> 0;
        const sync = Buffer.alloc(20);
        sync.set([0x90, 0xd4, 0, 4]);
        sync.writeUInt32BE((ahead - 7497) >>> 0, 4);
        sync.writeBigUInt64BE(time, 8);
        sync.writeUInt32BE(ahead, 16);
        socket.send(sync, controlPort, HOST);
    };
    let n = 0;
    for (; !isOver(); n++) {
        const timestamp = (start + n * 1024) >>> 0;
        if (n % 43 === 0) sendTime(n / 43);
        const header = Buffer.from([0x80, 0x60, (n >> 8) & 255, n & 255, 0, 0, 0, 0, 1, 2, 3, 4]);
        header.writeUInt32BE(timestamp, 4);
        const nonce = counterNonce(n);
        const packet = Buffer.concat([header, seal(key, nonce, frames[n % frames.length], header.subarray(4)), nonce.subarray(4)]);
        for (let copy = 0; copy < 3; copy++) socket.send(packet, dataPort, HOST);
        await sleep(Math.max(0, ((n + 1) * 1024000) / RATE - (performance.now() - begin)));
    }
    print(`  ${n} packets of sound sent, each three times`);
    socket.close();
}

/** Sends frames for some seconds. `encrypt(header, frame, n)` */
async function sendScreen(port, size, encrypt, length = SECONDS) {
    const data = await connect(port);
    data.on("error", () => {});
    const send = (header, payload) => data.write(Buffer.concat([header, payload]));
    const list = (has("--opening") ? OPENING : SHAPES).slice(...option("--steps", "0").split(",").map(Number));
    const isShapes = has("--shapes") || has("--opening");
    let next = 0;
    const shapes = list.map(([seconds, ...rest]) => ({ at: (next += Math.round(seconds * 30)) - Math.round(seconds * 30), rest }));
    const count = isShapes ? next : length * 30;
    let isStill = false;
    let sent = 0;
    const begin = performance.now();
    let picture;
    data.on("close", () => (data.closedAt = performance.now()));
    for (let n = 0; n < count && !data.closedAt; n++) {
        let isNew = !isShapes && (n === 0 || n === Math.floor(count / 2));
        let part;
        const shape = isShapes && shapes.find(({ at }) => at === n)?.rest;
        if (shape) {
            const [width, height, ...rest] = shape;
            const areas = rest.filter((area) => area !== "still");
            isNew = picture?.width !== width;
            if (isNew) picture = new Picture(width, height);
            picture.areas = width === 1280 ? areas : undefined;
            if (width === 1280 && has("--told")) part = [27 * 16, 0, 26 * 16, 720];
            isStill = areas.length < rest.length;
            print(`  ${(n / 30).toFixed(2)} s: ${width} x ${height}, ${JSON.stringify(rest)} (${Date.now()})`);
        } else if (isNew) picture = n ? new Picture(640, 320) : new Picture(320, 640);
        if (isNew) send(screenHeader(picture.avcc.length, 1, 0, 0x16, part), picture.avcc);
        if (isStill && !shape) {
            await sleep(Math.max(0, (n * 1000) / 30 - (performance.now() - begin)));
            continue;
        }
        const isKey = isNew || n % 60 === 0;
        // (the sound is sent 7497 samples ahead of its time)
        const inSound = (performance.now() - soundBegin) / 1000 - 7497 / RATE;
        picture.isWhite = has("--flash") && inSound > 0 && inSound % 1 < 0.1;
        const frame = picture.frame(isKey);
        if (has("--broken") && n % 10 === 9) randomBytes(3000).copy(frame, 5);
        const header = screenHeader(frame.length + size, 0, isKey ? 0x10 : 0, 0);
        send(header, encrypt(header, frame, sent++));
        if (n % 30 === 0) send(screenHeader(0, 2, 0, 0x1e), Buffer.alloc(0));
        if (!has("--burst") || n % 30 === 29) await sleep(Math.max(0, (n * 1000) / 30 - (performance.now() - begin)));
    }
    return { data, count };
}

/** Waits until the receiver has ended everything, and checks how. */
async function endedThere(rtsp, others) {
    const wait = async (is, seconds, what) => {
        for (const end = performance.now() + seconds * 1000; !is(); await sleep(5)) check(performance.now() < end, what);
    };
    const all = [["the control connection", rtsp.socket], ...others];
    const isClosed = (socket) => socket.destroyed || socket.readableEnded;
    // (a video that takes the window ends the picture by itself)
    const isOver = () => (has("--with-video") ? isClosed(rtsp.socket) : all.some(([, socket]) => isClosed(socket)));
    await wait(isOver, SECONDS, "nobody has ended it");
    const begin = performance.now();
    for (const [name, socket] of all) {
        await wait(() => isClosed(socket), 2, `${name} is still open`);
        print(`  ${name} is closed, ${Math.round(performance.now() - begin)} ms after the first`);
    }
    check(rtsp.isEnded && !rtsp.failure, `the control connection was broken off: ${rtsp.failure}`);
}

async function screen(isAgain) {
    const rtsp = await Rtsp.open();
    await pair(rtsp);
    const clock = await clockPort();
    const answer = await rtsp.plist("SETUP", {
        timingProtocol: "NTP", timingPort: clock.address().port, isScreenMirroringSession: true, combinedGetInfoWithControlSetup: true,
        deviceID: "AA:BB:CC:DD:EE:FF", sessionUUID: "S-1", timingPeerInfo: { Addresses: ["127.0.0.1"], ID: "x" },
    });
    check((BigInt(answer.info.features) >> 7n) & 1n, "the receiver doesn't take a screen");
    check(answer.info.displays?.[0].widthPixels === 1920, "no displays");
    const events = await Events.open(answer.eventPort, rtsp.secret);
    await rtsp.request("RECORD", "rtsp://127.0.0.1/1");
    rtsp.signsOfLife();
    // (an iPhone writes it as a signed number)
    const id = randomBytes(8).readBigUInt64BE() | (1n << 63n);
    const { streams } = await rtsp.plist("SETUP", { streams: [{ type: 110, streamConnectionID: id }] });
    const streamKey = (id) => Buffer.from(hkdfSync("sha512", rtsp.secret, `DataStream-Salt${id}`, "DataStream-Output-Encryption-Key", 32));
    const key = streamKey(id);
    const soundId = randomBytes(8).readBigUInt64BE() | (1n << 63n);
    const sound = await rtsp.plist("SETUP", {
        streams: [{
            type: 96, ct: 4, audioFormat: 0x400000, spf: 1024, sr: RATE, streamConnectionID: soundId, controlPort: 9,
            redundantAudio: 2, usingScreen: true, latencyMin: 0, latencyMax: 7497,
        }],
    });
    let isOver = false;
    const sending = sendSound(sound.streams[0], streamKey(soundId), () => isOver);
    // (iOS does so when the sound pauses)
    const isWatched = has("--until-ended") && !isAgain;
    const flushed = isWatched ? undefined : sleep((isAgain ? 2 : SECONDS) * 500).then(() => rtsp.request("FLUSH", "rtsp://127.0.0.1/1", { headers: { "RTP-Info": "seq=1;rtptime=1" } }));
    // the video of an app, out of the mirroring
    const video = has("--with-video") && !isAgain && sleep(Number(option("--video-at", 3)) * 1000).then(async () => {
        const queue = await openQueue(rtsp, events);
        await playStream(queue);
    });
    if (video) video.catch((e) => (rtsp.closed ? undefined : Promise.reject(e)));
    const encrypt = (header, frame, n) => seal(key, counterNonce(n), frame, header);
    const { data, count } = await sendScreen(streams[0].dataPort, 16, encrypt, isAgain ? 2 : SECONDS);
    if (isWatched) {
        await endedThere(rtsp, [["the event channel", events.socket], ["the picture", data]]);
        isOver = true;
        await sending;
        clock.close();
        print("  and once more, at once");
        return screen(true);
    }
    isOver = true;
    await sending;
    await flushed; // (it fails unless the answer is 200)
    print(`  ${count} frames sent`);
    check(clock.answers > (isAgain ? 1 : 5), "the receiver doesn't ask for the time");
    await rtsp.plist("TEARDOWN", { streams: [{ type: 110 }, { type: 96 }] });
    await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
    clock.close();
    for (const socket of [data, events.socket, rtsp.socket]) socket.destroy();
}

/** The pairing before HomeKit. Gives the shared secret. */
async function oldPair(rtsp) {
    const post = async (path, body) => (await rtsp.request("POST", path, { body, type: "application/octet-stream" })).body;
    const device = controller("x");
    const theirLongTerm = await post("/pair-setup", device.key);
    const own = generateKeyPairSync("x25519");
    const ownKey = rawKey(own.publicKey);
    const answer = await post("/pair-verify", Buffer.concat([Buffer.from([1, 0, 0, 0]), ownKey, device.key]));
    const theirKey = answer.subarray(0, 32);
    const shared = diffieHellman({ privateKey: own.privateKey, publicKey: publicKey(theirKey, "302a300506032b656e032100") });
    const part = (label) => sha(Buffer.from(label), shared).subarray(0, 16);
    const cipher = createCipheriv("aes-128-ctr", part("Pair-Verify-AES-Key"), part("Pair-Verify-AES-IV"));
    const signature = cipher.update(answer.subarray(32));
    check(
        verify(null, Buffer.concat([theirKey, ownKey]), publicKey(theirLongTerm, "302a300506032b6570032100"), signature),
        "the receiver's signature is wrong",
    );
    const proof = cipher.update(sign(null, Buffer.concat([ownKey, theirKey]), device.privateKey));
    await post("/pair-verify", Buffer.concat([Buffer.from([0, 0, 0, 0]), proof]));
    return shared;
}

async function oldScreen() {
    const rtsp = await Rtsp.open();
    const info = parsePlist((await rtsp.request("GET", "/info")).body);
    check(info.sourceVersion === "220.68", "this isn't the old receiver");
    await oldPair(rtsp);
    // the clock of the sender
    const clock = createSocket("udp4");
    let asked = 0;
    clock.on("message", (message, from) => {
        const reply = Buffer.from(message);
        reply[1] = 0xd3;
        message.copy(reply, 8, 24, 32);
        const now = Date.now() / 1000 + 2208988800;
        for (const at of [16, 24]) {
            reply.writeUInt32BE(Math.floor(now), at);
            reply.writeUInt32BE(Math.floor((now % 1) * 2 ** 32), at + 4);
        }
        clock.send(reply, from.port, from.address);
        asked++;
    });
    await new Promise((resolve) => clock.bind(0, resolve));
    await rtsp.plist("SETUP", { timingProtocol: "NTP", timingPort: clock.address().port, isScreenMirroringSession: true });
    const { streams } = await rtsp.plist("SETUP", { streams: [{ type: 110, streamConnectionID: 77 }] });
    await rtsp.request("RECORD", "rtsp://127.0.0.1/1");
    const cipher = createCipheriv("aes-128-ctr", randomBytes(16), randomBytes(16));
    const { data } = await sendScreen(streams[0].dataPort, 0, (_, frame) => cipher.update(frame));
    check(asked > 0, "the receiver didn't ask for the time");
    await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
    clock.close();
    for (const socket of [data, rtsp.socket]) socket.destroy();
}

async function appVideo() {
    const session = "1bd6ceeb-fffd-456c-a09c-996053a7a08c";
    const open = async () => {
        const socket = await connect(PORT);
        let text = "";
        socket.on("data", (data) => (text += data));
        /** Gives what has come up to `end`. */
        const until = async (end) => {
            for (let i = 0; i < 100 && !text.includes(end); i++) await sleep(50);
            check(text.includes(end), `no "${end.trim()}" came`);
            const at = text.indexOf(end) + end.length;
            const result = text.slice(0, at);
            text = text.slice(at);
            return result;
        };
        const ask = async (method, path, body = Buffer.alloc(0), type = "application/x-apple-binary-plist") => {
            const head = `${method} ${path} HTTP/1.1\r\nX-Apple-Session-ID: ${session}\r\nContent-Type: ${type}\r\n`;
            socket.write(Buffer.concat([Buffer.from(`${head}Content-Length: ${body.length}\r\n\r\n`), body]));
            const answer = await until("\r\n\r\n");
            const size = Number(/content-length: (\d+)/i.exec(answer)?.[1] ?? 0);
            for (let i = 0; i < 100 && text.length < size; i++) await sleep(50);
            text = text.slice(size);
            print(`  ${method} ${path} -> ${answer.split("\r\n")[0]}`);
            return Number(answer.split(" ")[1]);
        };
        return { socket, until, ask };
    };
    const [control, reverse] = [await open(), await open()];
    check((await control.ask("GET", "/server-info")) === 200, "no /server-info");
    check((await reverse.ask("POST", "/reverse")) === 101, "no reverse connection");
    const master = "mlhls://localhost/master.m3u8";
    const play = plist({ "Content-Location": master, "Start-Position-Seconds": 0, clientProcName: "YouTube", uuid: session });
    check((await control.ask("POST", "/play", play)) === 200, "/play was refused");
    const media = "mlhls://localhost/itag/234/mediadata.m3u8";
    const lists = [
        [master, `#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720\n${media}\n`],
        [media, "#EXTM3U\n#EXTINF:5.0,\nhttps://rr1.example.googlevideo.com/videoplayback/id/1/file/seg.ts?key=1\n#EXT-X-ENDLIST\n"],
    ];
    for (const [url, list] of lists) {
        const event = await reverse.until("</plist>");
        check(event.includes(`<string>${url}</string>`), `${url} wasn't asked for`);
        reverse.socket.write("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        const params = { FCUP_Response_URL: url, FCUP_Response_StatusCode: 200, FCUP_Response_Data: Buffer.from(list) };
        check((await control.ask("POST", "/action", plist({ type: "unhandledURLResponse", params }))) === 200, "/action was refused");
    }
    for (const [method, path] of [["GET", "/playback-info"], ["POST", "/rate?value=1.000000"], ["PUT", "/setProperty?actionAtItemEnd"], ["POST", "/stop"]]) {
        check((await control.ask(method, path)) === 200, `${path} was refused`);
    }
    for (const { socket } of [control, reverse]) socket.destroy();
}

/** Plays the video in the folder, with a pause, a jump and another video. */
async function playStream({ command, heard, seconds, time, isGone = () => false }) {
    const port = Number(option("--serve", 5099));
    let served = 0;
    const server = createServer(async (request, response) => {
        const [, list, part] = /\/itag\/(\d+)\/sq\/(\d+)$/.exec(request.url) ?? [];
        const data = list && await readFile(join(STREAM, `${list}-${part}`)).catch(() => null);
        served += data ? 1 : 0;
        await sleep(Number(option("--delay", 0)));
        response.writeHead(data ? 200 : 404, { "Content-Length": data?.length ?? 0 });
        if (!data || !has("--speed")) return response.end(data);
        // all connections together have this speed
        for (let at = 0; at < data.length && !response.destroyed; at += 16384) {
            const time = 16384 * 8 / 1000 / speed();
            free = Math.max(free, performance.now() - 20) + time;
            const wait = free - performance.now();
            if (wait > 0) await sleep(wait);
            response.write(data.subarray(at, at + 16384));
        }
        response.end();
    });
    let free = 0;
    const begin = performance.now();
    const speeds = option("--speed", "0").split(",").map((step) => step.split(":").map(Number)).map((step) => step.length > 1 ? step : [0, ...step]);
    const speed = () => speeds.findLast(([from]) => performance.now() - begin >= from * 1000)[1];
    await new Promise((resolve) => server.listen(port, "127.0.0.1", resolve));
    const states = [];
    const infos = [];
    const properties = [];
    let isOver = false;
    const questions = [];
    const listen = async () => {
        while (!isOver) {
            const message = await heard();
            if (message.url) {
                questions.push(message.url);
                const list = message.url.split("/").at(-2);
                const name = message.url.endsWith("master.m3u8") ? "master.m3u8" : `${basename(list)}.m3u8`;
                const text = await readFile(join(STREAM, name), "utf8").catch(() => "");
                const data = Buffer.from(text.replaceAll("HOST", `http://127.0.0.1:${port}`));
                // (as iOS 27 answers)
                await command({
                    type: "unhandledURL", kind: "response",
                    response: { FCUP_Response_URL: message.url, FCUP_Response_RequestID: message.id, FCUP_Response_StatusCode: 0, FCUP_Response_Data: data },
                });
            } else if (message.type === "playbackInfo") infos.push(message.info);
            else if (message.type === "property") properties.push(message);
            else {
                const name = message.name ?? message.kind;
                print(`  the receiver says ${message.type}/${name}`);
                states.push(`${message.type}/${name}`);
            }
        }
    };
    const listening = listen().catch((e) => { if (!isOver) throw e; });
    const until = async (is, what) => {
        const end = performance.now() + 30_000;
        while (!is()) {
            check(performance.now() < end, `waited in vain: ${what}`);
            await sleep(20);
        }
    };
    const state = async (name) => {
        await until(() => states.includes(`playbackState/${name}`), name);
        states.length = 0;
    };
    let number = 100;
    const position = async () => {
        infos.length = 0;
        await command({ type: "playbackInfo", kind: "request", messageID: ++number });
        await until(() => infos.length, "the position");
        const { position, duration, playbackState } = infos[0];
        const now = { at: seconds(position), length: duration && seconds(duration), state: playbackState };
        print(`  ${now.at.toFixed(2)} s of ${now.length} s, ${now.state}`);
        return now;
    };
    const insert = async (uuid, start) => {
        const item = { uuid, mediaType: "streaming", "Content-Location": option("--location", "mlhls://localhost/master.m3u8"), "Start-Position": time(start), clientProcName: "YouTube" };
        await command({ type: "insertPlayQueueItem", item });
        await command({ type: "setRate", rate: 1.0 });
    };
    await insert("0F1E2D3C-AAAA-BBBB-CCCC-001122334457", 5);
    await state("playing");
    if (has("--until-ended")) {
        // (with a screen the connection may end before anything is told)
        if (has("--stop-after")) void sleep(1000 * Number(option("--stop-after"))).then(() => command({ type: "stop" })).catch(() => {});
        const end = performance.now() + SECONDS * 1000;
        while (!states.includes("playbackState/stopped") && !isGone()) {
            check(performance.now() < end, "nobody has ended it");
            await sleep(20);
        }
        isOver = true;
        server.close();
        server.closeAllConnections();
        return;
    }
    if (has("--only-watch")) {
        const half = 500 * Number(option("--watch", 3));
        await sleep(half);
        if (has("--pause")) {
            await command({ type: "setRate", rate: 0.0 });
            await sleep(1000 * PAUSE);
            await command({ type: "setRate", rate: 1.0 });
        }
        // what a phone wants to know now and then, and something nobody knows
        for (const property of ["playbackAccessLog", "playbackErrorLog", "selectedMediaArray", "somethingElse"]) {
            await command({ type: "property", kind: "request", messageID: ++number, property });
            await until(() => properties.length, property);
            const answer = properties.pop();
            check(Number(answer.messageID) === number, "an answer to something else");
            print(`  ${property}: ${JSON.stringify(answer.value, (_, value) => (typeof value === "bigint" ? Number(value) : value))}`);
            if (property === "playbackAccessLog") check(answer.value.length && answer.value.at(-1).uri.startsWith("mlhls:"), "no access log");
        }
        if (has("--jump")) await command({ type: "seek", kind: "request", messageID: ++number, time: time(Number(option("--jump"))) });
        await sleep(half);
        await position();
        await command({ type: "stop" });
        await sleep(500);
        isOver = true;
        server.close();
        server.closeAllConnections();
        return;
    }
    await sleep(200);
    const first = await position();
    check(first.length > 50 && first.at >= 4 && first.at < 9, "the wrong place");
    await sleep(1000 * Number(option("--watch", 3)));
    check((await position()).at > first.at + 2, "the video doesn't go on");
    await command({ type: "setRate", rate: 0.0 });
    await state("paused");
    await sleep(500);
    const paused = await position();
    await sleep(1000 * Number(option("--pause", 1)));
    check(Math.abs((await position()).at - paused.at) < 0.1, "it goes on in a pause");
    await command({ type: "seek", kind: "request", messageID: ++number, time: time(40) });
    await sleep(1500);
    const later = await position();
    check(Math.abs(later.at - 40) < 0.5 && later.state === "paused", "the wrong place after a jump");
    await command({ type: "setRate", rate: 1.0 });
    await state("playing");
    await sleep(2000);
    check((await position()).at > 41, "it doesn't go on after the jump");
    // another quality: the phone takes the video away and gives it again, all at once. Told that it's over, it
    // hangs up (seen with iOS 27.4 and YouTube)
    const [old, next] = ["57", "59"].map((end) => ({ uuid: `0F1E2D3C-AAAA-BBBB-CCCC-0011223344${end}` }));
    const place = (await position()).at;
    states.length = 0;
    const item = {
        ...next, mediaType: "streaming", clientProcName: "YouTube", "Start-Position": time(place),
        "Content-Location": option("--location", "mlhls://localhost/master.m3u8"),
    };
    const jump = { item: next, SeekID: 0, snapBehavior: 5, time: time(place), minSnapTime: time(place), maxSnapTime: time(place) };
    const steps = [
        { type: "removePlayQueueItem", item: old },
        { type: "setRate", rate: 1.0 },
        { type: "insertPlayQueueItem", item, metadata: { title: "x" } },
        { type: "seek", kind: "request", messageID: ++number, ...jump },
    ];
    const isStopped = () => states.includes("playbackState/stopped");
    if (has("--insert-first")) steps.unshift(steps.splice(2, 1)[0]);
    await Promise.all(steps.map((step) => command(step)));
    await until(() => isStopped() || (states.includes("playbackState/playing") && states.includes("seek/response")), "the video in another quality");
    check(!isStopped(), "the receiver says that it's over, in the middle of a change: the phone hangs up");
    const again = await position();
    check(Math.abs(again.at - place) < 2 && again.state === "playing", "another place after the change");
    states.length = 0;
    // another video
    await command({ type: "stop" });
    await state("stopped");
    const before = questions.length;
    await insert("0F1E2D3C-AAAA-BBBB-CCCC-001122334458", 0);
    await state("playing");
    check(has("--location") || questions.length > before, "the second video didn't ask for its playlists");
    // to its end
    await command({ type: "seek", kind: "request", messageID: ++number, time: time(first.length - 4) });
    await until(() => states.includes("notification/itemPlayedToEnd"), "the end");
    await command({ type: "stop" });
    await sleep(500);
    print(`  ${served} parts and ${questions.length} playlists were fetched`);
    isOver = true;
    server.close();
    server.closeAllConnections();
    void listening;
}

/** The stream for the videos of apps on a connection. */
async function openQueue(rtsp, events) {
    const { streams } = await rtsp.plist("SETUP", {
        streams: [{
            type: 130, controlType: 1, clientTypeUUID: "A6B27562-B43A-4F2D-B75F-82391E250194",
            clientUUID: "0F1E2D3C-AAAA-BBBB-CCCC-001122334455", channelID: "AA:BB:CC:DD:EE:FF-RCS-1",
        }],
    });
    const stream = Number(streams[0].streamID);
    check(Number(streams[0].type) === 130 && stream > 0, "the queue has no number");
    const command = (message, wrapped = true) =>
        rtsp.request("POST", "/command", {
            body: plist(wrapped ? { params: { data: plist(message) } } : message),
            type: "application/x-apple-binary-plist", protocol: "HTTP/1.1",
            headers: { "X-Apple-ProtocolVersion": 1, "X-Apple-Session-ID": "0F1E2D3C-AAAA-BBBB-CCCC-001122334456", "X-Apple-StreamID": stream },
        });
    /** The next message of the receiver, and how it came. */
    const heard = async () => {
        const raw = await events.next();
        check(raw.stream === stream, `a message for the stream ${raw.stream}`);
        if (raw.xml) return { form: 4, url: /<string>(mlhls:[^<]+)</.exec(raw.xml)[1], id: Number(/RequestID<\/key>\s*<integer>(\d+)/.exec(raw.xml)[1]) };
        const wrapped = raw.params?.data;
        const message = wrapped ? parsePlist(wrapped) : raw;
        const { FCUP_Response_URL: url, FCUP_Response_RequestID: id } = message.request ?? {};
        const form = message.type === "unhandledURL" ? 1 : wrapped ? 2 : 3;
        return url ? { form, url, id: Number(id) } : message;
    };
    const time = (seconds) => ({ value: Math.round(seconds * 1000), timescale: 1000, flags: 1, epoch: 0 });
    const seconds = ({ value, timescale }) => Number(value) / Number(timescale);
    return { command, heard, seconds, time, isGone: () => rtsp.closed };
}

/** The video of an app with the play queue, as iOS 27 begins it. */
async function videoQueue() {
    const rtsp = await Rtsp.open();
    const info = parsePlist((await rtsp.request("GET", "/info")).body);
    check((BigInt(info.features) >> 49n) & 1n, "the receiver doesn't have the play queue");
    await pair(rtsp);
    const { eventPort } = await rtsp.plist("SETUP", {
        timingProtocol: "PTP", deviceID: "AA:BB:CC:DD:EE:FF", sessionUUID: "S-1", timingPeerInfo: { Addresses: ["127.0.0.1"], ID: "x" },
    });
    const events = await Events.open(eventPort, rtsp.secret);
    await rtsp.request("RECORD", "rtsp://127.0.0.1/1");
    rtsp.signsOfLife();
    const { command, heard, seconds, time } = await openQueue(rtsp, events);
    /** Waits for a message of the kind, "playbackState/playing". */
    const wait = async (wanted) => {
        for (;;) {
            const message = await heard();
            const name = message.url ? "question" : `${message.type}/${message.name ?? message.kind}`;
            print(`  the receiver says ${name}${message.form ? ` (way ${message.form})` : ""}`);
            if (name === wanted) return message;
        }
    };
    const uuid = "0F1E2D3C-AAAA-BBBB-CCCC-001122334457";
    const master = "mlhls://localhost/master.m3u8";
    if (STREAM) {
        await playStream({ command, heard, seconds, time });
        // (it isn't a mirrored screen: the connection stays)
        await rtsp.request("POST", "/feedback");
        await rtsp.plist("TEARDOWN", { streams: [{ type: 130 }] });
        await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
        for (const socket of [events.socket, rtsp.socket]) socket.destroy();
        return;
    }
    await command({
        type: "insertPlayQueueItem",
        item: { uuid, mediaType: "streaming", "Content-Location": master, "Start-Position": time(30), clientProcName: "YouTube" },
    });
    await command({ type: "setProperty", property: "actionAtItemEnd", value: 1 });
    await command({ type: "setRate", rate: 1.0 });
    check((await wait("notification/currentItemChanged")).itemCurrent.uuid === uuid, "another item");
    const media = "mlhls://localhost/itag/234/mediadata.m3u8";
    const lists = [
        [master, `#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720\n${media}\n`],
        [media, `#EXTM3U\n${"#EXTINF:60.0,\nhttps://rr1.example.googlevideo.com/videoplayback/id/1/file/seg.ts?key=1\n".repeat(3)}#EXT-X-ENDLIST\n`],
    ];
    const form = Number(option("--form", 1));
    for (const [url, list] of lists) {
        let question;
        do question = await wait("question"); while (question.form !== form);
        check(question.url === url, `${question.url} was asked for`);
        const params = { FCUP_Response_URL: url, FCUP_Response_RequestID: question.id, FCUP_Response_StatusCode: 200, FCUP_Response_Data: Buffer.from(list) };
        await command({ type: "unhandledURLResponse", params }, form !== 3);
    }
    await wait("playbackState/playing");
    let number = 0;
    const position = async () => {
        await command({ type: "playbackInfo", kind: "request", messageID: ++number });
        const answer = await wait("playbackInfo/response");
        check(Number(answer.messageID) === number, "the answer to another question");
        return { at: seconds(answer.info.position), length: seconds(answer.info.duration), state: answer.info.playbackState };
    };
    const first = await position();
    check(first.length === 180 && first.at >= 30 && first.at < 33 && first.state === "playing", `odd: ${JSON.stringify(first)}`);
    await sleep(1000);
    check((await position()).at > first.at + 0.8, "the video doesn't go on");
    await command({ type: "setRate", rate: 0.0 });
    await wait("playbackState/paused");
    await command({ type: "seek", kind: "request", messageID: ++number, item: { uuid }, time: time(100) });
    await wait("seek/response");
    const later = await position();
    check(later.at === 100 && later.state === "paused", `odd after a seek: ${JSON.stringify(later)}`);
    await command({ type: "somethingNew", value: 1 });
    await command({ type: "stop" });
    await wait("playbackState/stopped");
    await rtsp.plist("TEARDOWN", { streams: [{ type: 130 }] });
    await rtsp.request("POST", "/feedback");
    await rtsp.request("TEARDOWN", "rtsp://127.0.0.1/1");
    for (const socket of [events.socket, rtsp.socket]) socket.destroy();
}

const KINDS = { "--home": appleHome, "--airplay1": airplay1, "--screen": screen, "--old-screen": oldScreen, "--app-video": appVideo, "--queue": videoQueue };
await (Object.entries(KINDS).find(([name]) => has(name))?.[1] ?? (() => airplay2()))();
print("the session worked");
