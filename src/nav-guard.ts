// 鼠标/数位板"前进/后退"侧键与键盘"浏览器后退/前进"键的全局拦截。
// 这些事件会让 WebView 走原生前进/后退（WKBackForwardList），页面可能被打空成白屏；
// 这里在捕获阶段 preventDefault，应用内导航只走 Vue Router 的内存历史。
import { navigateBackWithFallback } from "./router";

export function isNavMouseButton(button: number): boolean {
  return button === 3 || button === 4;
}

export function isNavKey(key: string): boolean {
  return key === "BrowserBack" || key === "BrowserForward";
}

// 回退动作只在"按下"时触发一次（mousedown 的 button 3 / keydown 的 BrowserBack）；
// mouseup / auxclick 只拦截默认行为，避免一次侧键触发两次回退。
// 前进（button 4 / BrowserForward）只拦截，不做应用内动作。
export function installNavGuard(
  onNavigateBack: () => void = navigateBackWithFallback,
  target: Window = window,
): () => void {
  const onMouseDown = (e: Event) => {
    const button = (e as MouseEvent).button;
    if (!isNavMouseButton(button)) return;
    e.preventDefault();
    if (button === 3) onNavigateBack();
  };
  const onMouseOther = (e: Event) => {
    if (isNavMouseButton((e as MouseEvent).button)) e.preventDefault();
  };
  const onKey = (e: Event) => {
    const key = (e as KeyboardEvent).key;
    if (!isNavKey(key)) return;
    e.preventDefault();
    if (key === "BrowserBack") onNavigateBack();
  };
  target.addEventListener("mousedown", onMouseDown, { capture: true, passive: false });
  target.addEventListener("mouseup", onMouseOther, { capture: true, passive: false });
  target.addEventListener("auxclick", onMouseOther, { capture: true, passive: false });
  target.addEventListener("keydown", onKey, { capture: true });
  return () => {
    target.removeEventListener("mousedown", onMouseDown, { capture: true });
    target.removeEventListener("mouseup", onMouseOther, { capture: true });
    target.removeEventListener("auxclick", onMouseOther, { capture: true });
    target.removeEventListener("keydown", onKey, { capture: true });
  };
}
