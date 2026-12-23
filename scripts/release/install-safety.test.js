#!/usr/bin/env node

// Offline shell proofs. Every destination and download is a disposable fixture;
// curl, uname, and sudo are intercepted so no real installation or network runs.
const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const repo = path.resolve(__dirname, "../..");
const bytes = '#!/bin/sh\necho executed >> "$INSTALL_TEST_EXECUTED"\necho "codewhale 0.9.11"\n';

function executable(file, body) {
  fs.writeFileSync(file, body, { mode: 0o755 });
}

function fixture(t, kind) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "cw-install-safety-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const home = path.join(root, "home");
  const bin = path.join(root, "tools");
  const archive = path.join(root, "archive");
  const assets = path.join(root, "assets");
  for (const dir of [home, bin, archive, assets]) fs.mkdirSync(dir);
  fs.copyFileSync(path.join(repo, "scripts/release/install.sh"), path.join(archive, "install.sh"));
  for (const name of ["codewhale", "codew"]) {
    executable(path.join(archive, name), bytes);
    executable(path.join(assets, `${name}-macos-arm64`), bytes);
  }
  const hash = crypto.createHash("sha256").update(bytes).digest("hex");
  fs.writeFileSync(path.join(assets, "codewhale-artifacts-sha256.txt"),
    `${hash}  codewhale-macos-arm64\n${hash}  codew-macos-arm64\n`);
  executable(path.join(bin, "uname"), '#!/bin/sh\ncase "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac\n');
  executable(path.join(bin, "sudo"), '#!/bin/sh\necho sudo >> "$INSTALL_TEST_EXECUTED"\nexit 97\n');
  executable(path.join(bin, "codewhale"), '#!/bin/sh\necho shadow >> "$INSTALL_TEST_EXECUTED"\nexit 98\n');
  executable(path.join(bin, "curl"), `#!/bin/sh
url=""; output=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) shift; output="$1" ;;
    http*) url="$1" ;;
  esac
  shift
done
printf '%s\n' "$url" >> "$INSTALL_TEST_DOWNLOADS"
asset="$(basename "$url")"
cp "$INSTALL_TEST_ASSETS/$asset" "$output"
`);
  const destination = path.join(home, ".local", "bin");
  const env = { ...process.env, HOME: home, PATH: `${bin}:${process.env.PATH}`,
    CODEWHALE_VERSION: "v0.9.11", CODEWHALE_INSTALL_DIR: destination,
    PREFIX: path.dirname(destination), INSTALL_TEST_ASSETS: assets,
    INSTALL_TEST_EXECUTED: path.join(root, "executed"),
    INSTALL_TEST_DOWNLOADS: path.join(root, "downloads") };
  for (const key of ["CODEWHALE_RELEASE_BASE_URL", "DEEPSEEK_TUI_RELEASE_BASE_URL", "CODEWHALE_SKIP_GLIBC_CHECK", "DEEPSEEK_TUI_SKIP_GLIBC_CHECK", "DEEPSEEK_SKIP_GLIBC_CHECK", "TERMUX_VERSION"]) delete env[key];
  function run() {
    const script = kind === "website" ? path.join(repo, "web/public/install.sh") : path.join(archive, "install.sh");
    return spawnSync(kind === "website" ? "sh" : "bash", [script], { env, encoding: "utf8", timeout: 10000 });
  }
  function prepare() { fs.mkdirSync(env.CODEWHALE_INSTALL_DIR, { recursive: true }); }
  function untouched() { assert.equal(fs.existsSync(env.INSTALL_TEST_EXECUTED), false, "installers must not execute existing files or sudo"); }
  return { root, home, bin, archive, assets, destination, env, run, prepare, untouched };
}

for (const kind of ["website", "archive"]) {
  test(`${kind}: fresh installation verifies bytes, executable modes, and PATH shadowing`, t => {
    const f = fixture(t, kind);
    const result = f.run();
    assert.equal(result.status, 0, result.stderr);
    for (const name of ["codewhale", "codew"]) {
      const installed = path.join(f.destination, name);
      assert.equal(fs.readFileSync(installed, "utf8"), bytes);
      assert.ok(fs.statSync(installed).mode & 0o111);
    }
    assert.match(result.stdout, /PATH selects/);
    assert.ok(result.stdout.includes(`"${fs.realpathSync(f.destination)}/codewhale" update`), result.stdout);
    if (kind === "website") {
      const downloads = fs.readFileSync(f.env.INSTALL_TEST_DOWNLOADS, "utf8").trim().split("\n");
      assert.equal(downloads.length, 3);
      assert.ok(downloads.every(url => url.startsWith("https://github.com/Hmbown/CodeWhale/releases/download/v0.9.11/")));
    }
    f.untouched();
  });

  test(`${kind}: rerunning an identical installation preserves its files`, t => {
    const f = fixture(t, kind);
    assert.equal(f.run().status, 0);
    const file = path.join(f.destination, "codewhale");
    const before = fs.statSync(file);
    const result = f.run();
    assert.equal(result.status, 0, result.stderr);
    assert.equal(fs.statSync(file).ino, before.ino);
    assert.equal(fs.readFileSync(file, "utf8"), bytes);
    f.untouched();
  });

  test(`${kind}: refuses a newer existing binary without downgrading or executing it`, t => {
    const f = fixture(t, kind); f.prepare();
    const primary = path.join(f.destination, "codewhale");
    const newer = bytes.replace("0.9.11", "0.9.12");
    executable(primary, newer);
    const result = f.run();
    assert.notEqual(result.status, 0);
    assert.ok(result.stderr.includes(primary), result.stderr);
    assert.match(result.stderr, /mktemp -d/);
    assert.equal(fs.readFileSync(primary, "utf8"), newer);
    assert.equal(fs.existsSync(path.join(f.destination, "codew")), false);
    f.untouched();
  });

  for (const name of ["codew", "codewhale-tui"]) {
    test(`${kind}: conflicting ${name} prevents the first install write`, t => {
      const f = fixture(t, kind); f.prepare();
      const file = path.join(f.destination, name);
      executable(file, "unrelated bytes");
      const result = f.run();
      assert.notEqual(result.status, 0);
      assert.ok(result.stderr.includes(file), result.stderr);
      assert.equal(fs.readFileSync(file, "utf8"), "unrelated bytes");
      assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
      f.untouched();
    });
  }

  test(`${kind}: refuses a symlink destination and preserves its target`, t => {
    const f = fixture(t, kind); f.prepare();
    const target = path.join(f.root, "foreign");
    executable(target, "unrelated bytes");
    const alias = path.join(f.destination, "codew");
    fs.symlinkSync(target, alias);
    assert.notEqual(f.run().status, 0);
    assert.ok(fs.lstatSync(alias).isSymbolicLink());
    assert.equal(fs.readFileSync(target, "utf8"), "unrelated bytes");
    assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
    f.untouched();
  });

  test(`${kind}: managed directories are refused without invoking sudo`, t => {
    const f = fixture(t, kind);
    f.env.PREFIX = path.join(f.home, ".cargo");
    f.env.CODEWHALE_INSTALL_DIR = path.join(f.env.PREFIX, "bin");
    const result = f.run();
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, /managed\/system/);
    assert.equal(fs.existsSync(path.join(f.env.CODEWHALE_INSTALL_DIR, "codewhale")), false);
    f.untouched();
  });

  test(`${kind}: a destination created during publication is never overwritten`, t => {
    const f = fixture(t, kind);
    executable(path.join(f.bin, "ln"), `#!/bin/sh
destination="$2$(basename "$1")"
printf 'another writer' > "$destination"
exec /bin/ln "$@"
`);
    assert.notEqual(f.run().status, 0);
    assert.equal(fs.readFileSync(path.join(f.destination, "codewhale"), "utf8"), "another writer");
    assert.equal(fs.existsSync(path.join(f.destination, "codew")), false);
    assert.equal(fs.readdirSync(f.destination).some(name => name.startsWith(".codewhale-install.")), false);
    f.untouched();
  });

  for (const collision of ["directory", "directory symlink"]) {
    test(`${kind}: a raced ${collision} cannot redirect publication`, t => {
      const f = fixture(t, kind);
      const foreign = path.join(f.root, "foreign-directory");
      fs.mkdirSync(foreign);
      f.env.INSTALL_TEST_FOREIGN = foreign;
      const create = collision === "directory"
        ? 'mkdir "$destination"'
        : '/bin/ln -s "$INSTALL_TEST_FOREIGN" "$destination"';
      executable(path.join(f.bin, "ln"), `#!/bin/sh
 destination="$2$(basename "$1")"
 ${create}
 exec /bin/ln "$@"
 `);
      const result = f.run();
      assert.notEqual(result.status, 0, result.stdout);
      assert.doesNotMatch(result.stdout, /Installed checksummed|Done\. Commands/);
      const target = path.join(f.destination, "codewhale");
      assert.equal(fs.lstatSync(target).isSymbolicLink(), collision === "directory symlink");
      assert.deepEqual(fs.readdirSync(target), []);
      assert.deepEqual(fs.readdirSync(foreign), []);
      assert.equal(fs.existsSync(path.join(f.destination, "codew")), false);
      assert.equal(fs.readdirSync(f.destination).some(name => name.startsWith(".codewhale-install.")), false);
      f.untouched();
    });
  }
}

test("website: a checksum mismatch stops before any installation", t => {
  const f = fixture(t, "website");
  fs.writeFileSync(path.join(f.assets, "codew-macos-arm64"), "tampered");
  const result = f.run();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /checksum mismatch/);
  assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
  f.untouched();
});

test("archive: a missing second binary stops before the first installation", t => {
  const f = fixture(t, "archive");
  fs.unlinkSync(path.join(f.archive, "codew"));
  const result = f.run();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /not found in archive/);
  assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
  f.untouched();
});

test("website: Termux never downloads a Linux binary", t => {
  const f = fixture(t, "website");
  f.env.TERMUX_VERSION = "fixture";
  const result = f.run();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Android\/Termux needs the Android/);
  assert.equal(fs.existsSync(f.env.INSTALL_TEST_DOWNLOADS), false);
  assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
  f.untouched();
});

function useLinuxHost(f, arch, glibc) {
  executable(path.join(f.bin, "uname"), `#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo ${arch} ;; esac\n`);
  executable(path.join(f.bin, "getconf"), `#!/bin/sh\n[ "$1" = "GNU_LIBC_VERSION" ] && echo "glibc ${glibc}"\nexit 0\n`);
  executable(path.join(f.bin, "curl"), '#!/bin/sh\nprintf "called\\n" >> "$INSTALL_TEST_CURL_SENTINEL"\nexit 42\n');
  f.env.INSTALL_TEST_CURL_SENTINEL = path.join(f.root, "curl-sentinel");
}

test("website: riscv64 fails at platform detection before any download", t => {
  const f = fixture(t, "website");
  useLinuxHost(f, "riscv64", "2.39");
  const result = f.run();
  assert.equal(result.status, 1, result.stderr);
  assert.notEqual(result.status, 42);
  assert.match(result.stderr, /Linux riscv64 prebuilt assets are not published/);
  assert.match(result.stderr, /release pipeline builds no riscv64 target/);
  assert.match(result.stderr, /rquickjs-sys/);
  assert.equal(fs.existsSync(f.env.INSTALL_TEST_CURL_SENTINEL), false);
  assert.equal(fs.existsSync(f.env.INSTALL_TEST_DOWNLOADS), false);
  assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
  f.untouched();
});

test("website: Linux arm64 v0.9.5 on glibc 2.35 fails glibc preflight before download", t => {
  const f = fixture(t, "website");
  useLinuxHost(f, "arm64", "2.35");
  f.env.CODEWHALE_VERSION = "v0.9.5";
  const result = f.run();
  assert.equal(result.status, 1, result.stderr);
  assert.notEqual(result.status, 42);
  assert.match(result.stderr, /Codewhale v0\.9\.5 linux-arm64 assets require glibc 2\.39/);
  assert.match(result.stderr, /This system reports glibc 2\.35/);
  assert.match(result.stderr, /static musl builds/);
  assert.match(result.stderr, /source with Cargo/);
  assert.equal(fs.existsSync(f.env.INSTALL_TEST_CURL_SENTINEL), false);
  assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
  f.untouched();
});

for (const [version, glibc] of [["v0.9.5", "2.39"], ["v0.9.6", "2.35"]]) {
  test(`website: Linux arm64 ${version} on glibc ${glibc} passes preflight and reaches download`, t => {
    const f = fixture(t, "website");
    useLinuxHost(f, "arm64", glibc);
    f.env.CODEWHALE_VERSION = version;
    const result = f.run();
    assert.equal(result.status, 42, result.stderr);
    assert.ok(fs.readFileSync(f.env.INSTALL_TEST_CURL_SENTINEL, "utf8").includes("called"));
    assert.ok(result.stdout.includes("Installing Codewhale for linux-arm64"), result.stdout);
    assert.equal(fs.existsSync(path.join(f.destination, "codewhale")), false);
    f.untouched();
  });
}

// The GLIBC preflight is unreachable through the end-to-end fixtures above
// (they install on a faked Darwin host), so exercise it directly: a fixture
// binary carrying GLIBC_99.9 always loses against any real host glibc, which
// drives the error path whose wording distinguishes the current static-musl
// assets from the older GNU arm64 builds (round-5 review: that wording had
// no coverage). The installer is a straight-through script with no main
// guard, so the harness sources its function preamble only, cut at the
// first executable statement of the install flow.
test("archive: glibc preflight reports the musl-static guidance for too-old hosts", t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "cw-glibc-preflight-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const bin = path.join(root, "codewhale-glibc-fixture");
  // 2.35 and 99.9 both appear: the preflight must reject on the HIGHEST
  // requirement, not the first one it happens to scan.
  fs.writeFileSync(bin, "\x7fELF-fixture\x00GLIBC_2.35\x00GLIBC_99.9\x00");
  const script = path.join(repo, "scripts", "release", "install.sh");
  const lines = fs.readFileSync(script, "utf8").split("\n");
  const mainAt = lines.findIndex((line) => line.startsWith('case "$BIN_DIR" in'));
  assert.ok(mainAt > 0, "release installer layout changed; update this harness");
  const preamble = lines.slice(0, mainAt).join("\n");
  // Pin the detected host so the too-old branch is deterministic on any
  // machine (macOS/Windows dev boxes, musl containers): fake `uname` reports
  // Linux and fake `getconf` reports glibc 2.39, which loses to the
  // fixture's GLIBC_99.9 requirement. The exported bypass vars are dropped
  // here too (same cleanup as fixture() above) so a developer's environment
  // cannot silence the fixture.
  const fakeHostBin = path.join(root, "fake-host");
  fs.mkdirSync(fakeHostBin);
  executable(path.join(fakeHostBin, "uname"), '#!/bin/sh\necho Linux\n');
  executable(path.join(fakeHostBin, "getconf"), '#!/bin/sh\necho "glibc 2.39"\n');
  function preflight(extraEnv, target) {
    const env = { ...process.env, PATH: `${fakeHostBin}:${process.env.PATH}` };
    for (const key of ["CODEWHALE_SKIP_GLIBC_CHECK", "DEEPSEEK_TUI_SKIP_GLIBC_CHECK", "DEEPSEEK_SKIP_GLIBC_CHECK"]) {
      delete env[key];
    }
    return spawnSync(
      "bash",
      ["-c", `${preamble}\npreflight_glibc '${target}'`],
      { env: { ...env, ...extraEnv }, encoding: "utf8", timeout: 10000 },
    );
  }

  const blocked = preflight({}, bin);
  assert.equal(blocked.status, 1, blocked.stderr);
  assert.match(blocked.stderr, /requires GLIBC_99\.9/);
  assert.match(blocked.stderr, /static \(musl\) builds/);
  assert.match(blocked.stderr, /GNU libc builds linked against glibc 2\.39/);
  assert.match(blocked.stderr, /cargo install codewhale-cli --locked/);

  const bypassed = preflight({ CODEWHALE_SKIP_GLIBC_CHECK: "1" }, bin);
  assert.equal(bypassed.status, 0, bypassed.stderr);

  const clean = path.join(root, "codewhale-clean-fixture");
  fs.writeFileSync(clean, "\x7fELF-fixture without glibc markers");
  const passThrough = preflight({}, clean);
  assert.equal(passThrough.status, 0, passThrough.stderr);
});
