// 书内搜索：只做原始偏移到渲染 DOM 的转换，不在页面层重复扣减命中次数。
import type { ContentBlock } from "./markdown";

export function clearSearchMarks(root: HTMLElement | null): void {
  root?.querySelectorAll("mark.native-search").forEach((mark) => {
    const parent = mark.parentNode;
    if (!parent) return;
    parent.replaceChild(document.createTextNode(mark.textContent ?? ""), mark);
    parent.normalize();
  });
}

function matchStarts(haystack: string[], query: string[]): number[] {
  if (query.length === 0) return [];
  const starts: number[] = [];
  outer: for (let start = 0; start + query.length <= haystack.length; start += 1) {
    for (let index = 0; index < query.length; index += 1) {
      if (haystack[start + index].toLocaleLowerCase() !== query[index].toLocaleLowerCase()) continue outer;
    }
    starts.push(start);
  }
  return starts;
}

export function countMatches(haystack: string, query: string): number {
  return matchStarts(Array.from(haystack), Array.from(query)).length;
}

export function countOccurrencesBefore(source: string, query: string, offset: number): number {
  const rangeEnd = Math.max(0, Math.min(Math.trunc(offset), Array.from(source).length));
  return countMatches(Array.from(source).slice(0, rangeEnd).join(""), query);
}

/** 原始命中按渲染顺序定位；标题命中使用标题自身的第 0 次，绝不再读正文。 */
export function findInBlock(
  root: HTMLElement,
  query: string,
  unitId: number,
  occurrence = 0,
): Range | null {
  if (!query) return null;
  const scope = root.querySelector<HTMLElement>(`[data-search-unit="${unitId}"]`) ?? root;
  const titles = Array.from(scope.querySelectorAll<HTMLElement>(".seg-title"));
  const bodies = Array.from(scope.querySelectorAll<HTMLElement>("[data-unit-content]"));
  let skip = Math.max(0, Math.trunc(occurrence));
  for (const target of [...titles, ...bodies]) {
    const matches = matchStarts(Array.from(target.textContent ?? ""), Array.from(query));
    if (skip < matches.length) return rangeAtMatch(target, query, matches[skip]);
    skip = Math.max(0, skip - matches.length);
  }
  return null;
}

/** 当前 raw text 对应的单个渲染块：第 N 次只能来自本块的 raw offset。 */
export function findRenderedRange(root: HTMLElement, query: string, occurrence: number): Range | null {
  const matches = matchStarts(Array.from(root.textContent ?? ""), Array.from(query));
  const start = matches[Math.max(0, Math.trunc(occurrence))];
  return start === undefined ? null : rangeAtMatch(root, query, start);
}

function rawBlockText(block: ContentBlock): string {
  if (block.text) return block.text;
  return block.img ? `![${block.img.alt}](${block.img.name})` : "";
}

/** 在原文中顺序寻找块的实际位置；分隔换行和图片标记都自然计入下一块的起点。 */
function rawBlockStart(source: string[], blockText: string, from: number): number {
  const needle = Array.from(blockText);
  if (needle.length === 0) return -1;
  outer: for (let start = Math.max(0, from); start + needle.length <= source.length; start += 1) {
    for (let index = 0; index < needle.length; index += 1) {
      if (source[start + index] !== needle[index]) continue outer;
    }
    return start;
  }
  return -1;
}

/**
 * 将后端命中参数转换为真实 DOM Range。
 * 标题命中只看标题；正文块单独维护渲染索引，不能让图片块占用 `.md` 的下标。
 */
export function findSearchHitRange(
  root: HTMLElement,
  query: string,
  unitId: number,
  source: string | undefined,
  blocks: ContentBlock[],
  sourceStart: number,
  titleSearch: boolean,
): Range | null {
  const scope = root.querySelector<HTMLElement>(`[data-search-unit="${unitId}"]`);
  if (!scope) return null;
  if (titleSearch) {
    const title = scope.querySelector<HTMLElement>(".seg-title");
    if (!title) return null;
    const occurrence = Number.isInteger(sourceStart) && sourceStart >= 0
      ? countOccurrencesBefore(title.textContent ?? "", query, sourceStart)
      : 0;
    return findRenderedRange(title, query, occurrence);
  }
  if (!source || !Number.isInteger(sourceStart) || sourceStart < 0) {
    return findInBlock(root, query, unitId, 0);
  }

  const sourceChars = Array.from(source);
  const rendered = scope.querySelectorAll<HTMLElement>("[data-unit-content]");
  let renderedIndex = 0;
  let rawCursor = 0;
  for (const block of blocks) {
    const rawText = rawBlockText(block);
    const rawStart = rawBlockStart(sourceChars, rawText, rawCursor);
    if (rawStart < 0) return null;
    rawCursor = rawStart + Array.from(rawText).length;
    if (!block.text || !block.html) continue;
    const element = rendered[renderedIndex];
    renderedIndex += 1;
    const rawEnd = rawCursor;
    if (!element || sourceStart < rawStart || sourceStart > rawEnd) continue;
    const occurrence = countOccurrencesBefore(block.text, query, Math.max(0, sourceStart - rawStart));
    const range = findRenderedRange(element, query, occurrence);
    if (range) return range;
  }
  return null;
}

function rangeAtMatch(root: HTMLElement, query: string, matchStart: number): Range | null {
  const needle = Array.from(query);
  if (needle.length === 0) return null;
  const matchEnd = matchStart + needle.length;
  const nodes: Text[] = [];
  const collect = (parent: Node): void => {
    for (const child of Array.from(parent.childNodes)) {
      if (child.nodeType === Node.TEXT_NODE) nodes.push(child as Text);
      else collect(child);
    }
  };
  collect(root);
  let start: { node: Text; offset: number } | null = null;
  let end: { node: Text; offset: number } | null = null;
  let rawOffset = 0;
  for (const node of nodes) {
    const chars = Array.from(node.data);
    const endOffset = rawOffset + chars.length;
    if (start === null && matchStart >= rawOffset && matchStart < endOffset) {
      start = { node, offset: chars.slice(0, matchStart - rawOffset).join("").length };
    }
    if (start !== null && matchEnd <= endOffset) {
      end = { node, offset: chars.slice(0, matchEnd - rawOffset).join("").length };
      break;
    }
    rawOffset = endOffset;
  }
  if (!start || !end) return null;
  const range = root.ownerDocument.createRange();
  range.setStart(start.node, start.offset);
  range.setEnd(end.node, end.offset);
  return range;
}
