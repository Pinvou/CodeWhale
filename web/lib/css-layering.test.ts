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
  function insideLayerAt(offset: number, source: string = css): boolean {
    const stack: string[] = [];
    let pendingLayer = false;
    for (let i = 0; i < offset; i++) {
      const ch = source.charAt(i);
      if (
        ch === "@" &&
        source.startsWith("@layer", i) &&
        /[\s{};]/.test(i > 0 ? source.charAt(i - 1) : " ")
      ) {
        // Statement-form `@layer a, b;` only declares layer order; it opens
        // no block, so it must not latch the pending-layer flag onto the
        // next unrelated `{`. Peek past whitespace and comments: a `;`
        // before any `{` marks the statement form (and clears any latch).
        let j = i + "@layer".length;
        let statementForm = false;
        while (j < source.length) {
          if (source.startsWith("/*", j)) {
            const end = source.indexOf("*/", j + 2);
            if (end === -1) break;
            j = end + 2;
            continue;
          }
          const c = source.charAt(j);
          if (c === ";") {
            statementForm = true;
            break;
          }
          if (c === "{" || c === "}" || c === "@") break;
          j++;
        }
        pendingLayer = !statementForm;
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

  // Statement-form `@layer a, b;` declares layer order but opens no block,
  // so the first rule after it must stay unlayered. The old parser latched
  // its pending-layer flag onto that rule's `{`, misclassifying its body as
  // layered (the probe therefore sits inside the rule body: the wrongly
  // pushed layer is popped again by the rule's closing `}`).
  it("does not treat a statement-form @layer a, b; as opening a layer block", () => {
    const statement = "@layer a, b;\n.card { color: red; }\n";
    expect(insideLayerAt(statement.indexOf("color: red"), statement)).toBe(false);
    // Comments and whitespace between the keyword and the terminating `;`
    // must not hide the statement form either.
    const commented = "@layer /* order only */ a,\n  b;\n.card { color: red; }\n";
    expect(insideLayerAt(commented.indexOf("color: red"), commented)).toBe(false);
    // A block-form @layer after the statement still opens a layer: the rule
    // nested inside it is layered as expected.
    const statementThenBlock = "@layer a, b;\n@layer a {\n  .card { color: red; }\n}\n";
    expect(insideLayerAt(statementThenBlock.indexOf("color: red"), statementThenBlock)).toBe(true);
  });
});
