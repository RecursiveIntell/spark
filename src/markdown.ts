// Safe markdown rendering: marked -> DOMPurify. Highlights [needs receipt] markers.
import { marked } from "marked";
import DOMPurify from "dompurify";

marked.setOptions({ gfm: true, breaks: true });

export function renderMarkdown(src: string): string {
  const raw = marked.parse(src, { async: false }) as string;
  const fragment = DOMPurify.sanitize(raw, { ALLOWED_TAGS: ["p", "br", "hr", "strong", "em", "del", "s", "b", "i", "h1", "h2", "h3", "h4", "h5", "h6",
    "ul", "ol", "li", "blockquote", "code", "pre", "table", "thead", "tbody", "tr", "th", "td", "a", "input"],
    ALLOWED_ATTR: ["start", "title", "href", "type", "checked", "disabled"], ALLOW_DATA_ATTR: false,
    ALLOW_ARIA_ATTR: false, RETURN_DOM_FRAGMENT: true });
  if (!fragment) return "";
  // Model text is inert: links remain copyable without navigating the editor.
  for (const node of fragment.querySelectorAll("input")) {
    node.replaceWith(document.createTextNode(node.type === "checkbox" ? (node.checked ? "☑ " : "☐ ") : ""));
  }
  for (const link of fragment.querySelectorAll("a")) {
    const url = link.getAttribute("href");
    if (url && /^https?:\/\//i.test(url) && url !== link.textContent) link.append(` (${url})`);
    link.removeAttribute("href");
  }
  // Emphasize evidence markers in text nodes only. Replacing in the HTML
  // string also rewrote markers inside attributes (a link title or image
  // alt), which broke the attribute's quoting.
  const walker = document.createTreeWalker(fragment, NodeFilter.SHOW_TEXT);
  const matches: Text[] = [];
  while (walker.nextNode()) {
    const node = walker.currentNode as Text;
    if (node.data.includes(MARKER)) matches.push(node);
  }
  for (const node of matches) {
    const replacement = document.createDocumentFragment();
    node.data.split(MARKER).forEach((part, index) => {
      if (index > 0) {
        const marker = document.createElement("span");
        marker.className = "needs-receipt";
        marker.textContent = MARKER;
        replacement.append(marker);
      }
      replacement.append(part);
    });
    node.replaceWith(replacement);
  }
  const container = document.createElement("div");
  container.append(fragment);
  return container.innerHTML;
}

const MARKER = "[needs receipt]";

export function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;").replace(/'/g, "&#39;");
}