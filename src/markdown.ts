// Safe markdown rendering: marked -> DOMPurify. Highlights [needs receipt] markers.
import { marked } from "marked";
import DOMPurify from "dompurify";

marked.setOptions({ gfm: true, breaks: true });

export function renderMarkdown(src: string): string {
  const raw = marked.parse(src, { async: false }) as string;
  const clean = DOMPurify.sanitize(raw, { USE_PROFILES: { html: true } });
  // Emphasize evidence markers without introducing unsafe HTML.
  return clean.replace(/\[needs receipt\]/g, '<span class="needs-receipt">[needs receipt]</span>');
}

export function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}