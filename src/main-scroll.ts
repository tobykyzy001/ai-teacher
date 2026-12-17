// 主内容区的滚动重置。
// n-layout-content 的滚动并不总落在组件根元素（$el）上：Naive UI 内部会再套
// .n-layout-scroll-container，真正产生滚动的是内层容器（或移动端整页 window）。
// 换页时（长列表 → 短页面，例如书籍详情点"去做题"进入 QuizView）旧滚动位置会把
// 新页内容顶出视口，看起来就是"白屏"，所以把每一层都重置到顶部。

// NLayoutContent 实例的可选 scrollTo（Naive UI 通过 expose 提供）
interface ScrollableLike {
  scrollTo?: (options: ScrollToOptions) => void;
  $el?: unknown;
}

export interface WindowScrollLike {
  scrollTo(options: ScrollToOptions): void;
}

function resetElement(el: HTMLElement | null | undefined): void {
  if (!el) return;
  el.scrollTo({ top: 0 });
  el.scrollTop = 0;
}

export function resetMainScroll(
  main: ScrollableLike | null | undefined,
  win: WindowScrollLike = window,
): void {
  // 1) Naive UI 实例自身提供的 scrollTo（nativeScrollbar 时内部就是 $.scrollableElRef）
  main?.scrollTo?.({ top: 0 });

  // 2) 组件根元素本身（在 reading 页 / 部分布局下它才是滚动容器）
  const el = main?.$el as HTMLElement | undefined;
  resetElement(el);

  // 3) 内部所有 .n-layout-scroll-container（Naive UI 实际滚动的那一层）
  for (const container of el?.querySelectorAll<HTMLElement>(".n-layout-scroll-container") ?? []) {
    resetElement(container);
  }

  // 4) 移动端整页滚动兜底
  win.scrollTo({ top: 0 });
}
