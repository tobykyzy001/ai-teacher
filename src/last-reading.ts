import { ref } from "vue";

const KEY = "ai-teacher:last-reading";
const BOOK_KEY = "ai-teacher:last-reading-book";
function load(key: string): string | null {
  try { return localStorage.getItem(key); } catch { return null; }
}
export const lastReading = ref<string | null>(load(KEY));
const lastReadingBook = ref<number | null>(null);
export function rememberReading(path: string, bookId: number): void {
  lastReading.value = path;
  lastReadingBook.value = bookId;
  try {
    localStorage.setItem(KEY, path);
    localStorage.setItem(BOOK_KEY, String(bookId));
  } catch { /* 仅本运行内记忆 */ }
}
export function clearLastReading(bookId?: number): void {
  const matching = lastReadingBook.value !== null
    ? lastReadingBook.value === bookId
    : Number(load(BOOK_KEY)) === bookId;
  if (bookId !== undefined && !matching) return;
  lastReading.value = null;
  lastReadingBook.value = null;
  try {
    localStorage.removeItem(KEY);
    localStorage.removeItem(BOOK_KEY);
  } catch { /* 本地存储不可用 */ }
}
