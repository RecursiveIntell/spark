// Safe markdown rendering: marked -> DOMPurify. Highlights [needs receipt] markers.
import { marked } from "marked";
import DOMPurify from "dompurify";

marked.setOptions({ gfm: true, breaks: true });

export function renderMarkdown(src: string): string {
  const raw = marked.parse(src, { async: false }) as string;
  const fragment = DOMPurify.sanitize(raw, { USE_PROFILES: { html: true }, RETURN_DOM_FRAGMENT: true });
  if (!fragment) return "";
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
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}