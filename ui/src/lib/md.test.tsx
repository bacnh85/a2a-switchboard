import type { ComponentChildren, VNode } from "preact";
import { describe, expect, it } from "vitest";
import { renderMarkdown } from "./md";

function isVNode(x: unknown): x is VNode<Record<string, unknown>> {
  return typeof x === "object" && x !== null && "type" in x && "props" in x;
}

function childList(c: ComponentChildren): unknown[] {
  if (c == null || typeof c === "boolean") return [];
  return Array.isArray(c) ? c.flatMap(childList) : [c];
}

function collectTags(node: ComponentChildren): string[] {
  const out: string[] = [];
  for (const item of childList(node)) {
    if (isVNode(item)) {
      if (typeof item.type === "string") out.push(item.type);
      out.push(...collectTags(item.props.children as ComponentChildren));
    }
  }
  return out;
}

function collectText(node: ComponentChildren): string {
  const out: string[] = [];
  for (const item of childList(node)) {
    if (typeof item === "string" || typeof item === "number") {
      out.push(String(item));
    } else if (isVNode(item)) {
      out.push(collectText(item.props.children as ComponentChildren));
    }
  }
  return out.join("");
}

function findNodes(node: ComponentChildren, tag: string): VNode<Record<string, unknown>>[] {
  const out: VNode<Record<string, unknown>>[] = [];
  for (const item of childList(node)) {
    if (isVNode(item)) {
      if (item.type === tag) out.push(item);
      out.push(...findNodes(item.props.children as ComponentChildren, tag));
    }
  }
  return out;
}

describe("renderMarkdown — XSS-safe subset", () => {
  it("never emits raw html/script elements", () => {
    const raw = '<script>alert(1)</script>\n<img src=x onerror="alert(1)">';
    const out = renderMarkdown(raw);
    const tags = collectTags(out);
    expect(tags).not.toContain("script");
    expect(tags).not.toContain("img");
    expect(collectText(out)).toContain("<script>alert(1)</script>");
    expect(collectText(out)).toContain('<img src=x onerror="alert(1)">');
  });

  it("renders fenced code blocks", () => {
    const el = renderMarkdown("```json\n{\"a\": 1}\n```");
    const pres = findNodes(el, "pre");
    expect(pres).toHaveLength(1);
    expect(pres[0].props["data-lang"]).toBe("json");
    expect(collectText(pres[0])).toBe('{"a": 1}');
  });

  it("renders inline code, bold, italic, links", () => {
    const el = renderMarkdown("a `code` **bold** *em* https://example.com");
    expect(collectTags(el)).toContain("code");
    expect(collectTags(el)).toContain("strong");
    expect(collectTags(el)).toContain("em");
    const links = findNodes(el, "a");
    expect(links).toHaveLength(1);
    expect(links[0].props.href).toBe("https://example.com");
    expect(links[0].props.rel).toBe("noreferrer noopener");
  });

  it("renders a paragraph immediately followed by a dash list", () => {
    const el = renderMarkdown("intro line\n- one\n- two");
    const blocks = childList(el.props.children as ComponentChildren).filter(isVNode);
    expect(blocks.map((b) => b.type)).toEqual(["p", "ul"]);
    expect(collectText(blocks[0])).toBe("intro line");
    const items = findNodes(blocks[1], "li");
    expect(items.map((li) => collectText(li))).toEqual(["one", "two"]);
  });

  it("renders headings, quotes, lists without crashing", () => {
    const el = renderMarkdown("# h1\n## h2\n### h3\n> quoted\n- one\n- two\n\nplain");
    expect(collectTags(el)).toEqual(expect.arrayContaining(["h4", "h5", "h6", "blockquote", "ul", "li", "p"]));
  });

  it("passes through plain text unchanged in the DOM text", () => {
    expect(collectText(renderMarkdown(""))).toBe("");
    expect(collectText(renderMarkdown("```\nunclosed fence"))).toBe("unclosed fence");
    expect(collectText(renderMarkdown("**unclosed bold\n> quote"))).toContain("**unclosed bold");
  });

  it("renders #hashtag, #### heading, and bare > without hanging", () => {
    const out = renderMarkdown("#hashtag\n#### heading\n>");
    expect(collectTags(out)).toEqual(["p"]);
    expect(collectText(out)).toBe("#hashtag\n#### heading\n>");
  });
});
