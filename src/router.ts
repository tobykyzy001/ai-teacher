import { createMemoryHistory, createRouter, type RouteRecordRaw, type Router } from "vue-router";

// 路由历史完全放在内存里：不写 WebView 原生 window.history / WKBackForwardList，
// 数位板/鼠标"后退"侧键或系统手势不会把页面打空成白屏；应用内返回走 ReadingView 的 goBack()。
// 末尾兜底路由确保任何异常路径都重定向到 /today，避免 <router-view> 渲染为空。
export const routes: RouteRecordRaw[] = [
  { path: "/", redirect: "/today" },
  { path: "/today", component: () => import("./views/TodayView.vue") },
  { path: "/library", component: () => import("./views/LibraryView.vue") },
  { path: "/books/:bookId", component: () => import("./views/BookDetailView.vue") },
  { path: "/reading/:unitId", component: () => import("./views/ReadingView.vue") },
  { path: "/quiz/:unitId", component: () => import("./views/QuizView.vue") },
  { path: "/wrong", component: () => import("./views/WrongBookView.vue") },
  { path: "/settings", component: () => import("./views/SettingsView.vue") },
  { path: "/:pathMatch(.*)*", redirect: "/today" },
];

type MemoryHistory = ReturnType<typeof createMemoryHistory>;

// vue-router 的 createMemoryHistory() 的 state 只是空对象（不像 createWebHistory 那样维护
// state.back / state.forward），而 ReadingView 的 goBack() 依赖 router.options.history.state.back
// 判断是否有上一页。这里维护一份与内存栈同步的"上一页路径"：
// - push：新项记下推入前的路径作为 back；
// - replace：改写当前项，back 保持原值（首次导航是 replace，没有上一页）；
// - go：回退后上一页 = 再往前一项；到栈底为 undefined，前进时按栈序补回。
function withBackState(memory: MemoryHistory): MemoryHistory {
  // entries[i] 是第 i 项的"前驱路径"（i=0 恒为 undefined）；position 指向当前项
  const entries: (string | undefined)[] = [undefined];
  let position = 0;

  const push = memory.push.bind(memory);
  memory.push = (to, data) => {
    const current = memory.location;
    entries.splice(position + 1);
    entries.push(current);
    position = entries.length - 1;
    push(to, { ...data, back: entries[position] });
  };

  const replace = memory.replace.bind(memory);
  memory.replace = (to, data) => {
    replace(to, { ...data, back: entries[position] });
  };

  const go = memory.go.bind(memory);
  memory.go = (delta, shouldTrigger) => {
    go(delta, shouldTrigger);
    position = Math.max(0, Math.min(position + delta, entries.length - 1));
    // 内存历史的 state 是快照对象，把 back 同步进去，供 router.options.history.state.back 读取
    (memory.state as { back?: unknown }).back = entries[position];
  };

  return memory;
}

export function createAppRouter() {
  return createRouter({ history: withBackState(createMemoryHistory()), routes });
}

export const router = createAppRouter();

// 安全回退：内存路由栈还有上一页就 router.back()；
// 已在栈底（首次导航后没有 back）时兜底到图书列表页，且当前已在该页就不重复跳转。
function hasBackEntry(targetRouter: Router): boolean {
  const state = targetRouter.options.history.state as { back?: unknown } | null | undefined;
  return typeof state?.back === "string" && state.back.length > 0;
}

export function navigateBackWithFallback(targetRouter: Router = router): void {
  if (hasBackEntry(targetRouter)) {
    targetRouter.back();
  } else if (targetRouter.currentRoute.value.path !== "/library") {
    void targetRouter.push("/library");
  }
}
