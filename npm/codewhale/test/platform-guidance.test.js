const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

// The RISC-V "no prebuilt" guidance is triplicated (website installer, npm
// wrapper, Rust updater) and the Rust floor hint is duplicated (npm wrapper,
// npm preflight). This file pins the shared facts so a wording edit to one
// copy cannot silently desync the others — the same drift-guard pattern as
// glibc-guidance.test.js.
const repo = path.resolve(__dirname, "..", "..", "..");

const riscvCopies = {
  "website installer": path.join(repo, "web", "public", "install.sh"),
  "npm wrapper": path.join(repo, "npm", "codewhale", "scripts", "artifacts.js"),
  "rust updater": path.join(repo, "crates", "cli", "src", "update.rs"),
};

for (const [name, file] of Object.entries(riscvCopies)) {
  test(`riscv64 no-prebuilt guidance appears in the ${name}`, () => {
    const text = fs.readFileSync(file, "utf8");
    assert.match(text, /not published/);
    assert.match(text, /builds no riscv64 target/);
    assert.match(text, /rquickjs-sys 0\.15/);
    assert.match(text, /docs\/INSTALL\.md/);
  });
}

for (const [name, file] of Object.entries({
  "npm wrapper artifacts hint": path.join(repo, "npm", "codewhale", "scripts", "artifacts.js"),
  "npm preflight hint": path.join(repo, "npm", "codewhale", "scripts", "preflight-glibc.js"),
})) {
  test(`Rust floor hint appears in the ${name}`, () => {
    assert.match(fs.readFileSync(file, "utf8"), /Requires Rust 1\.89\+/);
  });
}
