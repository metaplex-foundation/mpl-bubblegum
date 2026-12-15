const path = require("path");
const fs = require("fs");
const { execFileSync, spawnSync } = require("child_process");

const idlDir = path.join(__dirname, "..", "idls");
const binaryInstallDir = path.join(__dirname, "..", ".crates");
const programDir = path.join(__dirname, "..", "programs", "bubblegum", "program");

const programName = "bubblegum";
const programId = "BGUMAp9Gq7iTEuizy4pqaxsTyUCBK68MDfK752saRPUY";

// The IDL is parsed straight from the source with anchor-cli 0.29 instead of
// `anchor build --idl`. anchor-cli 0.29's `build` still calls `cargo build-bpf`,
// which the Solana 4.x CLI no longer ships, and the IDL does not need an SBF
// build anyway. `anchor idl parse` gives the same IDL.
const anchorVersion = "0.29.0";
const anchorBin = path.join(binaryInstallDir, "bin", "anchor");

function installedAnchorVersion() {
    if (!fs.existsSync(anchorBin)) return undefined;
    return execFileSync(anchorBin, ["--version"], { encoding: "utf8" })
        .trim()
        .split(" ")
        .pop();
}

// anchor-cli 0.29's lockfile pins `time` 0.3.29, which does not compile on
// Rust 1.80+, so build it with the same toolchain CI uses for IDL generation.
function idlRustVersion() {
    const env = fs.readFileSync(path.join(__dirname, "..", ".github", ".env"), "utf8");
    return process.env.IDL_RUST_VERSION ?? env.match(/^IDL_RUST_VERSION=(.+)$/m)[1].trim();
}

// Without rustup the active toolchain is used, so it must predate 1.80.
function cargoCommand() {
    if (spawnSync("rustup", ["--version"], { stdio: "ignore" }).status === 0) {
        const toolchain = idlRustVersion();
        execFileSync("rustup", ["toolchain", "install", toolchain, "--profile", "minimal"], {
            stdio: "inherit",
        });
        return ["rustup", "run", toolchain, "cargo"];
    }

    const rustc = execFileSync("rustc", ["--version"], { encoding: "utf8" }).trim();
    const [major, minor] = rustc.split(" ")[1].split(".").map(Number);
    if (major > 1 || minor >= 80) {
        throw new Error(
            `anchor-cli ${anchorVersion} does not build on ${rustc}; install Rust ${idlRustVersion()} (or rustup).`
        );
    }
    return ["cargo"];
}

function ensureAnchorCli() {
    if (installedAnchorVersion() === anchorVersion) return;
    const [cargo, ...cargoArgs] = cargoCommand();
    execFileSync(
        cargo,
        [
            ...cargoArgs,
            "install",
            "--root",
            binaryInstallDir,
            "--locked",
            "--force",
            "anchor-cli",
            "--version",
            anchorVersion,
        ],
        { stdio: "inherit" }
    );
}

function anchorLangVersion() {
    const cargoToml = fs.readFileSync(path.join(programDir, "Cargo.toml"), "utf8");
    const match = cargoToml.match(/^anchor-lang\s*=\s*(?:"([^"]+)"|\{[^}]*version\s*=\s*"([^"]+)")/m);
    return match ? match[1] ?? match[2] : undefined;
}

ensureAnchorCli();

const idlPath = path.join(idlDir, `${programName}.json`);
execFileSync(anchorBin, ["idl", "parse", "--file", "src/lib.rs", "--out", idlPath], {
    cwd: programDir,
    stdio: "inherit",
});

const idl = JSON.parse(fs.readFileSync(idlPath, "utf8"));
idl.metadata = {
    ...idl.metadata,
    address: programId,
    origin: "anchor",
    binaryVersion: anchorVersion,
    libVersion: anchorLangVersion(),
};
fs.writeFileSync(idlPath, JSON.stringify(idl, null, 2));
console.log(`Generated ${programName} IDL at ${idlPath}.`);
