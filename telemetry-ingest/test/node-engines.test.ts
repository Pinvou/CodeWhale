import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

function read(relativePath: string): { engines?: { node?: string } } {
  return JSON.parse(readFileSync(new URL(relativePath, import.meta.url), "utf8")) as {
    engines?: { node?: string };
  };
}

describe("declared Node engines", () => {
  it("matches the union accepted by the installed test and deploy toolchains", () => {
    const pkg = read("../package.json");
    const vitest = read("../node_modules/vitest/package.json");
    const wrangler = read("../node_modules/wrangler/package.json");

    // Node 23/25 are unmaintained odd lines rejected by vitest; the declared
    // range must not advertise them, while every clause floor stays inside
    // both installed toolchains' ranges.
    expect(pkg.engines?.node).toBe("^22.19.0 || ^24.0.0 || >=26.0.0");
    expect(vitest.engines?.node).toBe("^22.12.0 || ^24.0.0 || >=26.0.0");
    expect(wrangler.engines?.node).toBe(">=22.19.0");
  });
});
