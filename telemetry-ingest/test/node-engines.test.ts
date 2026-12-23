import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

type Clause = { min: [number, number, number]; maxMajor: number | null };

function read(relativePath: string): { engines?: { node?: string } } {
  return JSON.parse(readFileSync(new URL(relativePath, import.meta.url), "utf8")) as {
    engines?: { node?: string };
  };
}

function parseClause(text: string, source: string): Clause {
  const caret = text.match(/^\^(\d+)\.(\d+)\.(\d+)$/);
  if (caret) {
    const major = Number(caret[1]);
    return {
      min: [major, Number(caret[2]), Number(caret[3])],
      maxMajor: major + 1,
    };
  }
  const gte = text.match(/^>=(\d+)(?:\.(\d+))?(?:\.(\d+))?$/);
  if (gte) {
    return {
      min: [Number(gte[1]), Number(gte[2] ?? 0), Number(gte[3] ?? 0)],
      maxMajor: null,
    };
  }
  throw new Error(
    `unsupported engines clause "${text}" in "${source}" — teach the parser before changing the range`,
  );
}

function parseRange(range: string, source: string): Clause[] {
  return range
    .split("||")
    .map((part) => parseClause(part.trim(), source));
}

function accepts(range: string, version: [number, number, number], source: string): boolean {
  return parseRange(range, source).some(({ min, maxMajor }) => {
    const [vMajor, vMinor, vPatch] = version;
    if (maxMajor !== null && vMajor >= maxMajor) return false;
    if (vMajor !== min[0]) return vMajor > min[0];
    if (vMinor !== min[1]) return vMinor > min[1];
    return vPatch >= min[2];
  });
}

describe("declared Node engines", () => {
  it("matches the union accepted by the installed test and deploy toolchains", () => {
    const pkg = read("../package.json");
    const vitest = read("../node_modules/vitest/package.json");
    const wrangler = read("../node_modules/wrangler/package.json");
    const declared = pkg.engines?.node;
    const vitestRange = vitest.engines?.node;
    const wranglerRange = wrangler.engines?.node;
    expect(declared).toBeTypeOf("string");
    expect(vitestRange).toBeTypeOf("string");
    expect(wranglerRange).toBeTypeOf("string");

    // Node 23/25 are unmaintained odd lines rejected by vitest; the declared
    // range must not advertise them, while every clause floor stays inside
    // both installed toolchains' ranges.
    for (const clause of parseRange(declared as string, "package.json")) {
      expect(
        accepts(vitestRange as string, clause.min, `vitest ${vitestRange}`),
        `declared floor ${clause.min.join(".")} must be inside vitest's ${vitestRange}`,
      ).toBe(true);
      expect(
        accepts(wranglerRange as string, clause.min, `wrangler ${wranglerRange}`),
        `declared floor ${clause.min.join(".")} must be inside wrangler's ${wranglerRange}`,
      ).toBe(true);
    }
    expect(accepts(declared as string, [22, 18, 9], "declared")).toBe(false);
    expect(accepts(declared as string, [21, 9, 9], "declared")).toBe(false);
    expect(accepts(declared as string, [22, 19, 0], "declared")).toBe(true);
    expect(accepts(declared as string, [23, 0, 0], "declared")).toBe(false);
    expect(accepts(declared as string, [24, 0, 0], "declared")).toBe(true);
    expect(accepts(declared as string, [24, 1, 0], "declared")).toBe(true);
    expect(accepts(declared as string, [25, 0, 0], "declared")).toBe(false);
    expect(accepts(declared as string, [26, 0, 0], "declared")).toBe(true);
    expect(() => parseClause("~22.19.0", "test")).toThrow(/unsupported engines clause/);
    expect(() => parseClause("22.x", "test")).toThrow(/unsupported engines clause/);
  });

  it("keeps its parser grammar in lockstep with the web copy", () => {
    // The engines parsers are independent copies (separate deployable
    // packages, so no shared module); pin the grammar literals in both
    // sources so one copy cannot silently drift from the other — the same
    // drift-guard pattern as npm/codewhale's glibc-guidance test.
    const webSource = readFileSync(
      new URL("../../web/lib/node-engines.test.ts", import.meta.url),
      "utf8",
    );
    const telemetrySource = readFileSync(
      new URL("node-engines.test.ts", import.meta.url),
      "utf8",
    );
    const grammarLiterals = [
      "/^\\^(\\d+)\\.(\\d+)\\.(\\d+)$/",
      "/^>=(\\d+)(?:\\.(\\d+))?(?:\\.(\\d+))?$/",
    ];
    for (const literal of grammarLiterals) {
      expect(webSource).toContain(literal);
      expect(telemetrySource).toContain(literal);
    }
  });
});
