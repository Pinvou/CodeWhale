import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import postcss, { type AtRule, type Declaration, type Node, type Root, type Rule } from "postcss";
import tailwindcss from "@tailwindcss/postcss";
import { beforeAll, describe, expect, it } from "vitest";

// Tailwind 4 emits utilities into `@layer utilities`, which beats every
// `@layer base` declaration regardless of specificity. The mobile CJK hero
// clamp must therefore stay OUTSIDE any layer so it beats `text-*` utilities,
// while the hyphens rules next to it stay in `@layer base`.
describe("globals.css mobile heading layering contract", () => {
  let root: Root;

  beforeAll(async () => {
    const from = fileURLToPath(new URL("../app/globals.css", import.meta.url));
    const result = await postcss([tailwindcss({ optimize: true })]).process(readFileSync(from, "utf8"), {
      from,
    });
    root = result.root;
  }, 30_000);

  function ancestors(node: Node): Node[] {
    const chain: Node[] = [];
    for (let parent = node.parent; parent; parent = parent.parent) {
      chain.push(parent);
    }
    return chain;
  }

  function layerAncestors(node: Node): AtRule[] {
    return ancestors(node).filter(
      (n): n is AtRule => n.type === "atrule" && "name" in n && n.name === "layer",
    );
  }

  function inLayer(node: Node, name: string): boolean {
    return layerAncestors(node).some((layer) => layer.params.trim().split(/\s+/)[0] === name);
  }

  function isMobileMaxWidthMedia(node: Node): boolean {
    return ancestors(node).some(
      (n) =>
        n.type === "atrule" &&
        "name" in n &&
        n.name === "media" &&
        "params" in n &&
        typeof n.params === "string" &&
        /max-width\s*:\s*(?:640px|40rem)(?:\D|$)/.test(n.params),
    );
  }

  it("keeps the h1 .font-cjk mobile clamp unlayered inside its max-width media query", () => {
    const clamps: Rule[] = [];
    root.walkRules((rule) => {
      if (
        rule.selector.includes("h1 .font-cjk") &&
        rule.nodes.some(
          (n) => n.type === "decl" && n.prop === "font-size" && n.value.includes("clamp("),
        )
      ) {
        clamps.push(rule);
      }
    });

    expect(clamps.length).toBeGreaterThan(0);
    for (const rule of clamps) {
      expect(isMobileMaxWidthMedia(rule)).toBe(true);
      expect(layerAncestors(rule)).toHaveLength(0);
    }
  });

  it("keeps the mobile hyphens auto/none declarations inside @layer base", () => {
    const decls: Declaration[] = [];
    root.walkDecls("hyphens", (decl) => {
      if (isMobileMaxWidthMedia(decl) && (decl.value === "auto" || decl.value === "none")) {
        decls.push(decl);
      }
    });

    expect(decls.length).toBeGreaterThan(0);
    expect(new Set(decls.map((decl) => decl.value))).toEqual(new Set(["auto", "none"]));
    for (const decl of decls) {
      expect(inLayer(decl, "base")).toBe(true);
    }
  });

  it("compiles Tailwind utilities into a utilities layer ordered after base", () => {
    const utilitiesRules: Rule[] = [];
    root.walkRules((rule) => {
      if (rule.selector === ".text-5xl" && inLayer(rule, "utilities")) {
        utilitiesRules.push(rule);
      }
    });
    expect(utilitiesRules.length).toBeGreaterThan(0);

    const layerOrder = root.nodes
      .filter((n): n is AtRule => n.type === "atrule" && n.name === "layer" && n.nodes !== undefined)
      .map((layer) => layer.params.trim());
    const baseIndex = layerOrder.indexOf("base");
    const utilitiesIndex = layerOrder.indexOf("utilities");
    expect(baseIndex).toBeGreaterThanOrEqual(0);
    expect(utilitiesIndex).toBeGreaterThan(baseIndex);
  });
});
