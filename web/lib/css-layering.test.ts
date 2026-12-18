import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// Tailwind 4 emits utilities into `@layer utilities`, which beats every
// `@layer base` declaration regardless of specificity. The mobile CJK hero
// clamp must therefore stay OUTSIDE any layer: it pairs with `text-5xl` on
// the install/faq/feed hero spans and exists to keep those headings inside
// a phone viewport (the round-5 review regression). The hyphens rules next
// to it have no competing utilities and stay layered.
describe("globals.css mobile heading layering contract", () => {
  // Comments are stripped up front so prose mentioning @layer cannot
  // influence the layer tracking or the string scans below.
  const css = readFileSync(new URL("../app/globals.css", import.meta.url), "utf8").replace(
    /\/\*[\s\S]*?\*\//g,
    "",
  );

  // Walks the stylesheet up to `offset` and reports whether any @layer
  // block is still open at that point. A layer opened anywhere above the
  // clamp — including a wrapper around the whole @media query — would push
  // the clamp under the utilities layer again, so the walk starts at the
  // top of the file rather than inside the media query.
  function insideLayerAt(offset: number): boolean {
    const stack: string[] = [];
    let pendingLayer = false;
    for (let i = 0; i < offset; i++) {
      const ch = css.charAt(i);
      if (
        ch === "@" &&
        css.startsWith("@layer", i) &&
        /[\s{};]/.test(i > 0 ? css.charAt(i - 1) : " ")
      ) {
        pendingLayer = true;
      } else if (ch === "{") {
        stack.push(pendingLayer ? "layer" : "block");
        pendingLayer = false;
      } else if (ch === "}") {
        stack.pop();
        pendingLayer = false;
      }
    }
    return stack.includes("layer");
  }

  // Extracts the full @media (max-width: 640px) block by brace matching, so
  // adding multi-line rules before the clamp cannot desync the extraction.
  function mediaBlock(): string {
    const start = css.indexOf("@media (max-width: 640px)");
    expect(start).toBeGreaterThanOrEqual(0);
    const open = css.indexOf("{", start);
    let depth = 0;
    for (let i = open; i < css.length; i++) {
      if (css.charAt(i) === "{") depth++;
      else if (css.charAt(i) === "}") {
        depth--;
        if (depth === 0) return css.slice(start, i + 1);
      }
    }
    return css.slice(start);
  }

  it("keeps the h1 .font-cjk mobile clamp unlayered so it beats text-* utilities", () => {
    const block = mediaBlock();
    const clampAt = block.indexOf("h1 .font-cjk");
    expect(clampAt).toBeGreaterThan(0);
    const clampOffset = css.indexOf("h1 .font-cjk", css.indexOf("@media (max-width: 640px)"));
    // No @layer may be open at the clamp selector, from anywhere above it in
    // the file (a wrapper around the whole @media query included).
    expect(insideLayerAt(clampOffset)).toBe(false);
    // The whole clamp rule is pinned, not just the font-size: dropping any
    // of the three properties must fail this contract.
    const rule = block.slice(clampAt, block.indexOf("}", clampAt));
    expect(rule).toContain("display: inline-block");
    expect(rule).toContain("font-size: clamp(1.6rem, 7.5vw, 2.2rem)");
    expect(rule).toContain("overflow-wrap: anywhere");
  });

  it("leaves the mobile hyphens rules layered (no competing utilities)", () => {
    const block = mediaBlock();
    expect(block).toContain("@layer base");
    expect(block).toContain("hyphens: auto");
    // The English override that turns heading hyphenation back off is part
    // of the same contract.
    expect(block).toContain('html[lang="en"] h1');
    expect(block).toContain("hyphens: none");
  });
});
