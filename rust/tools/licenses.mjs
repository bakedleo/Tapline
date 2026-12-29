// Writes the notices of everything that is in the programs and in the OBS plugin (tools/package.sh runs it):
//   node tools/licenses.mjs FOLDER
// FOLDER gets "LICENSE.txt" (Tapline's own licence, then the notices) and "Rust Standard Library.html". It stops if a package has no licence text:
// then its text from the package's repository belongs into installer/licenses, and its name into `kept` below.
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const target = "x86_64-pc-windows-msvc";
const cargo = (...args) => execFileSync("cargo", args, { cwd: root, encoding: "utf8", maxBuffer: 1 << 30 });
const read = (file) => readFileSync(file, "utf8").replace(/^\uFEFF/, "").replace(/\r\n?/g, "\n").replace(/\s+$/, "");

// Packages that come without the text of their licence: it is in installer/licenses, from their repositories.
const kept = [
    [/^accesskit/, ["accesskit-mit.txt", "accesskit-apache.txt", "accesskit-chromium.txt", "accesskit-authors.txt"]],
    [/^clipboard-win$/, ["clipboard-win.txt"]],
    [/^lyon_/, ["lyon-mit.txt"]],
    [/^profiling$/, ["profiling-mit.txt"]],
    [/^taffy$/, ["taffy.txt"]],
];

function licenceFiles(folder, inside = false) {
    const found = [];
    for (const entry of readdirSync(folder, { withFileTypes: true })) {
        const file = join(folder, entry.name);
        const fits = inside || /^(licen[sc]e|copying|copyright|notice|unlicense|authors)/i.test(entry.name);
        if (entry.isDirectory()) {
            if (!/^(tests?|examples|benches|target)$/i.test(entry.name)) found.push(...licenceFiles(file, fits));
        } else if (fits && !/\.(rs|html|json|toml|yml|yaml)$/i.test(entry.name)) {
            found.push(file);
        }
    }
    return found;
}

// what is really compiled in: neither the tools of the build nor the packages of the tests
const inside = new Set();
for (const name of ["tapline-app", "tapline-service"]) {
    const tree = cargo("tree", "--locked", "-p", name, "--target", target, "--features", `${name}/updates`,
        "-e", "normal,no-proc-macro", "--prefix", "none", "-f", "{p}");
    for (const line of tree.split("\n")) {
        const [, crate, version] = line.match(/^(\S+) v(\S+)/) ?? [];
        if (crate) inside.add(`${crate} ${version}`);
    }
}
const all = JSON.parse(cargo("metadata", "--locked", "--format-version", "1", "--filter-platform", target));
const tapline = all.packages.find((p) => p.name === "tapline-app").version;
const packages = all.packages.filter((p) => p.source && inside.has(`${p.name} ${p.version}`))
    .sort((a, b) => a.name.localeCompare(b.name, "en") || a.version.localeCompare(b.version, "en"));
const own = all.packages.filter((p) => !p.source && inside.has(`${p.name} ${p.version}`)).length;
if (packages.length + own !== inside.size) throw new Error("not every package was found");

const texts = new Map(); // by its words: the text and the packages that have it
const missing = [];
for (const p of packages) {
    let files = licenceFiles(dirname(p.manifest_path));
    // Tapline uses Slint under the GPL, not under one of its other licences
    if (p.license.startsWith("GPL-3.0-only OR LicenseRef-Slint")) files = files.filter((f) => /GPL-3\.0-only/.test(f));
    if (!files.some((f) => !/authors/i.test(f)))
        files.push(...(kept.find(([name]) => name.test(p.name))?.[1] ?? []).map((f) => join(root, "installer/licenses", f)));
    if (!files.some((f) => !/authors/i.test(f))) missing.push(`${p.name} ${p.version} (${p.license}) ${p.repository}`);
    for (const file of files) {
        const text = read(file);
        const words = text.replace(/\s+/g, " ").trim();
        if (!words) continue;
        if (!texts.has(words)) texts.set(words, { text, users: new Set() });
        texts.get(words).users.add(`${p.name} ${p.version}`);
    }
}
if (missing.length) throw new Error(`no licence text for:\n  ${missing.join("\n  ")}`);

const line = "=".repeat(100);
const wrap = (words) => {
    const rows = [""];
    for (const word of words) {
        if (rows.at(-1).length + word.length > 98) rows.push("");
        rows[rows.length - 1] += (rows.at(-1) ? " " : "") + word;
    }
    return rows.join("\n");
};
const part = (title, text) => `${line}\n${title}\n${line}\n\n${text}\n`;

// the comment at the top of the file is the notice
const shairport = read(join(root, "engine/src/airplay2/fairplay_setup.rs")).split("\n");
const notice = shairport.slice(1, shairport.findIndex((row) => !row.startsWith("//"))).map((row) => row.replace(/^\/\/ ?/, ""));
if (!notice.join(" ").includes("Mike Brady") || !notice.join(" ").includes("Permission is hereby granted"))
    throw new Error("the notice of Shairport Sync isn't where it was");

const mpl = packages.filter((p) => p.license.includes("MPL"));
const parts = [
    part("Tapline", `Tapline ${tapline}, Copyright (C) 2026 Zehner Software and contributors
Free software under the GNU General Public License, version 3: its text is at the top of this file. It
comes with ABSOLUTELY NO WARRANTY.
The OBS plugin (tapline-airplay.dll) may be used under version 2 of that licence or any later one.

Source code: https://github.com/bakedleo/Tapline/tree/v${tapline}
        and: https://git.szehner.com/claude/tapline/src/tag/v${tapline}

What follows are the notices of the work of others that is part of Tapline.`),
    part("Code that Tapline is based on", `SonoraPlay by Nursultan, https://github.com/nrksu1tan/SonoraPlay (GPL-3.0)
    The AirPlay engine is a Rust port of it. It continues ShairportQt by Frank Friemel
    (https://github.com/Frank-Friemel/ShairportQt), based on Shairport by James Laird
    (https://github.com/abrasive/shairport), with the AirPlay 2 receiver by Adrien Toubiana.
RustPlay, https://github.com/alvarilloo/rustplay, Copyright (C) 2026 The RustPlay contributors (GPL-3.0-or-later),
and UxPlay, https://github.com/FDH2/UxPlay, with its playfair library (GPL-3.0)
    The key of the older screen mirroring, and how the videos of apps are requested.
doubletake, https://github.com/omarroth/doubletake (LGPL-3.0-or-later)
    The format of the mirrored screen.
OBS Studio, https://obsproject.com (GPL-2.0-or-later)
    The plugin uses its interface.

The GNU General Public License, version 3, is at the top of this file.`),
    part("Shairport Sync, https://github.com/mikebrady/shairport-sync (the replies of the FairPlay setup)", notice.join("\n").trim()),
    part("Porchlight (parts of the video window and of the popup stack)", read(join(root, "screen/LICENSE-Porchlight.txt"))),
    part("Slint's logo in the app", `By SixtyFPS GmbH, https://slint.dev, under the Creative Commons Attribution-NoDerivatives 4.0 International
license: https://creativecommons.org/licenses/by-nd/4.0/legalcode`),
    part("Source code of the packages under the Mozilla Public License 2.0", `These packages are used unchanged. Their source code is available here:\n\n${
        mpl.map((p) => `${p.name} ${p.version}\n    https://static.crates.io/crates/${p.name}/${p.name}-${p.version}.crate\n    ${p.repository}`).join("\n")}`),
    part(`The ${packages.length} Rust packages in the programs`, `Their licence texts follow below. The Rust standard library has its own file, "Rust Standard Library.html".\n\n${
        packages.map((p) => `${p.name} ${p.version}: ${p.license}${p.repository ? `, ${p.repository}` : ""}`).join("\n")}`),
    ...[...texts.values()].map(({ text, users }) => part(wrap(["For:", ...[...users].map((u, i) => u + (i < users.size - 1 ? "," : ""))]), text)),
];

const folder = resolve(process.argv[2] ?? "");
if (!process.argv[2]) throw new Error("node tools/licenses.mjs FOLDER");
mkdirSync(folder, { recursive: true });
// (Notepad of older versions of Windows wants both characters, and the mark for UTF-8)
const everything = [`${read(join(root, "../LICENSE"))}\n`, ...parts].join("\n");
writeFileSync(join(folder, "LICENSE.txt"), "\uFEFF" + everything.replace(/\n/g, "\r\n"));
const rust = execFileSync("rustc", ["--print", "sysroot"], { cwd: root, encoding: "utf8" }).trim();
copyFileSync(join(rust, "share/doc/rust/COPYRIGHT-library.html"), join(folder, "Rust Standard Library.html"));
console.log(`notices of ${packages.length} packages, ${texts.size} texts`);
