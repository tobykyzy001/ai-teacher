export interface ReadingImage {
  alt: string;
  name: string;
}

export interface ContentBlock {
  img?: ReadingImage;
  /** 没有本地 images_dir 时，图片标记保留在文本中，不能静默丢失。 */
  text?: string;
  html?: string;
}

function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** 行内代码先占位，保证代码内容里的 *、~~ 与链接语法不被当成 Markdown。 */
export function renderInline(value: string): string {
  const codes: string[] = [];
  let out = value.replace(/`([^`\n]+)`/g, (_, code: string) => {
    const token = `\u0000${codes.length}\u0000`;
    codes.push(`<code>${escapeHtml(code)}</code>`);
    return token;
  });
  out = escapeHtml(out);
  out = out
    .replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>")
    .replace(/\*([^*\n]+)\*/g, "<em>$1</em>")
    .replace(/~~([^~\n]+)~~/g, "<del>$1</del>")
    .replace(
      /\[([^\]\n]+)\]\((https?:\/\/[^)\s]+)\)/g,
      '<a href="$2" target="_blank" rel="noopener noreferrer">$1</a>',
    );
  return out.replace(/\u0000(\d+)\u0000/g, (_, index: string) => (codes[Number(index)] ?? ""));
}

function splitTableRow(value: string): string[] {
  let row = value;
  if (row.startsWith("|")) row = row.slice(1);
  if (row.endsWith("|")) row = row.slice(0, -1);
  return row.split("|").map((cell) => cell.trim());
}

function isTableSeparator(value: string): boolean {
  return value.includes("|") && /^[\s|:-]+$/.test(value) && value.includes("-");
}

/** 轻量、无 raw HTML 的 Markdown 子集；支持局部流式文本的安全重复渲染。 */
export function renderMarkdown(source: string): string {
  const lines = source.split(/\r?\n/);
  const out: string[] = [];
  let list: { type: "ul" | "ol"; items: string[] } | null = null;
  let para: string[] = [];
  let code: string[] | null = null;
  let fence = "";

  const flushList = (): void => {
    if (!list) return;
    out.push(`<${list.type}>${list.items.map((item) => `<li>${item}</li>`).join("")}</${list.type}>`);
    list = null;
  };
  const flushPara = (): void => {
    if (para.length === 0) return;
    out.push(`<p>${para.join("\n")}</p>`);
    para = [];
  };
  const flushAll = (): void => {
    flushList();
    flushPara();
  };

  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i];
    const line = raw.trim();
    const openingFence = line.match(/^(`{3,}|~{3,})(.*)$/);
    if (code !== null) {
      if (openingFence && openingFence[1][0] === fence[0] && openingFence[1].length >= fence.length) {
        out.push(`<pre><code>${escapeHtml(code.join("\n"))}</code></pre>`);
        code = null;
        fence = "";
      } else {
        code.push(raw);
      }
      continue;
    }
    if (openingFence) {
      flushAll();
      code = [];
      fence = openingFence[1];
      continue;
    }
    if (line === "") {
      flushAll();
      continue;
    }
    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1].trim())) {
      flushAll();
      const header = splitTableRow(line);
      i += 1;
      const rows: string[][] = [];
      while (i + 1 < lines.length) {
        const next = lines[i + 1].trim();
        if (next === "" || !next.startsWith("|")) break;
        rows.push(splitTableRow(next));
        i += 1;
      }
      const thead = `<thead><tr>${header.map((cell) => `<th>${renderInline(cell)}</th>`).join("")}</tr></thead>`;
      const tbody = rows
        .map((row) => `<tr>${row.map((cell) => `<td>${renderInline(cell)}</td>`).join("")}</tr>`)
        .join("");
      out.push(`<table>${thead}${tbody ? `<tbody>${tbody}</tbody>` : ""}</table>`);
      continue;
    }
    const heading = line.match(/^(#{1,6})\s+(.+)$/);
    if (heading) {
      flushAll();
      const level = Math.min(heading[1].length + 2, 6);
      out.push(`<h${level}>${renderInline(heading[2])}</h${level}>`);
      continue;
    }
    const quote = line.match(/^>\s*(.+)$/);
    if (quote) {
      flushAll();
      out.push(`<blockquote>${renderInline(quote[1])}</blockquote>`);
      continue;
    }
    const bullet = line.match(/^[-*]\s+(.+)$/);
    if (bullet) {
      flushPara();
      if (list?.type !== "ul") {
        flushList();
        list = { type: "ul", items: [] };
      }
      list.items.push(renderInline(bullet[1]));
      continue;
    }
    const ordered = line.match(/^\d+(?:\s+[.)]\s*|[.)]\s+|\s*、\s*)(.+)$/);
    if (ordered) {
      flushPara();
      if (list?.type !== "ol") {
        flushList();
        list = { type: "ol", items: [] };
      }
      list.items.push(renderInline(ordered[1]));
      continue;
    }
    flushList();
    para.push(renderInline(line));
  }
  if (code !== null) out.push(`<pre><code>${escapeHtml(code.join("\n"))}</code></pre>`);
  flushAll();
  return out.join("");
}

/** 拆分 EPUB 本地插图；代码围栏里的图片语法仍然是代码。 */
export function contentBlocks(content: string, hasImagesDir: boolean): ContentBlock[] {
  const blocks: ContentBlock[] = [];
  let buf: string[] = [];
  let fence: string | null = null;
  const flush = (): void => {
    const text = buf.join("\n");
    if (text.trim()) blocks.push({ text, html: renderMarkdown(text) });
    buf = [];
  };
  for (const line of content.split("\n")) {
    const openingFence = line.trim().match(/^(`{3,}|~{3,})/);
    if (fence) {
      buf.push(line);
      if (openingFence && openingFence[1][0] === fence[0] && openingFence[1].length >= fence.length) fence = null;
      continue;
    }
    if (openingFence) {
      fence = openingFence[1];
      buf.push(line);
      continue;
    }
    const image = hasImagesDir ? line.trim().match(/^!\[([^\]]*)\]\(([^)\s]+)\)$/) : null;
    if (image) {
      flush();
      blocks.push({ img: { alt: image[1], name: image[2] } });
    } else {
      buf.push(line);
    }
  }
  flush();
  return blocks;
}
