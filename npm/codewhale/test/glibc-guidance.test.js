const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

// The glibc guidance lives in four near-copies (npm preflight, the Rust
// updater, the release installer, and the website installer). Each copy's
// own behavior is tested where it lives; this file pins the shared facts so
// a wording edit to one copy cannot silently desync the others (round-5
// review: the copies already drifted in phrasing once).
const repo = path.resolve(__dirname, "..", "..", "..");

const alignedCopies = {
  "npm preflight": path.join(repo, "npm", "codewhale", "scripts", "preflight-glibc.js"),
  "rust updater": path.join(repo, "crates", "cli", "src", "update.rs"),
  "release installer": path.join(repo, "scripts", "release", "install.sh"),
};

for (const [name, file] of Object.entries(alignedCopies)) {
  test(`glibc guidance shared facts appear in the ${name}`, () => {
    const text = fs.readFileSync(file, "utf8");
    // Current assets are static musl builds.
    assert.match(text, /static \(musl\) builds/);
    // Older arm64 assets were GNU libc builds from Ubuntu 24.04 / glibc 2.39.
    assert.match(text, /GNU libc builds linked against/);
    assert.match(text, /glibc 2\.39/);
    // The concrete incompatibility example stays anchored.
    assert.match(text, /Ubuntu 22\.04 \(glibc 2\.35\)/);
  });
}

test("website installer keeps its own static-musl guidance for older releases", () => {
  const text = fs.readFileSync(
    path.join(repo, "web", "public", "install.sh"),
    "utf8",
  );
  assert.match(text, /static musl builds/);
  assert.match(text, /GNU libc builds/);
  // The floor is templated here: `required="2.39"` rendered into
  // "require glibc $required or newer".
  assert.match(text, /required="2\.39"/);
});
