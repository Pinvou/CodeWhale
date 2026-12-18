import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// Tailwind 4 emits utilities into `@layer utilities`, which beats every
// `@layer base` declaration regardless of specificity. The mobile CJK hero
// clamp must therefore stay OUTSIDE any layer: it pairs with `text-5xl` on
// the install/faq/feed hero spans and exists to keep those headings inside
// a phone viewport (the round-5 review regression). The hyphens rules next
// to it have no competing utilities and stay layered.
describe("globals.css mobile heading layering contract", () => {
  const css = readFileSync(new URL("../app/globals.css", import.meta.url), "utf8");

  it("keeps the h1 .font-cjk mobile clamp unlayered so it beats text-* utilities", () => {
    const mediaStart = css.indexOf("@media (max-width: 640px)");
    expect(mediaStart).toBeGreaterThanOrEqual(0);
    const mediaBlock = css.slice(mediaStart, css.indexOf("\n}", mediaStart));
    const clampAt = mediaBlock.indexOf("h1 .font-cjk");
    expect(clampAt).toBeGreaterThan(0);
    // Everything between the media query opening and the clamp rule must
    // not enter a layer: an `@layer base {` (or any layer block) before the
    // selector would push the clamp under the utilities layer again.
    // Comments are stripped first so prose mentioning @layer cannot
    // false-positive the check.
    const preamble = mediaBlock
      .slice(0, clampAt)
      .replace(/\/\*[\s\S]*?\*\//g, "");
    expect(preamble).not.toMatch(/@layer/);
    expect(mediaBlock.slice(clampAt)).toContain("clamp(1.6rem, 7.5vw, 2.2rem)");
  });

  it("leaves the mobile hyphens rules layered (no competing utilities)", () => {
    const mediaStart = css.indexOf("@media (max-width: 640px)");
    const mediaBlock = css.slice(mediaStart, css.indexOf("\n}", mediaStart));
    expect(mediaBlock).toContain("@layer base");
    expect(mediaBlock).toContain("hyphens: auto");
  });
});
