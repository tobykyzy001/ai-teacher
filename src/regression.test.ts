// @vitest-environment happy-dom
import { describe, expect, it } from "vitest";
import { contentBlocks, renderInline, renderMarkdown } from "./markdown";
import { countOccurrencesBefore, findInBlock, findRenderedRange, findSearchHitRange } from "./search-jump";
import { applyThemeToDom, isDarkTheme } from "./theme-mode";
import { installHomeEndKeys } from "./utils";

function renderSearchUnit(source: string, title: string) {
  const root = document.createElement("div");
  const section = document.createElement("section");
  section.dataset.searchUnit = "7";
  const heading = document.createElement("h4");
  heading.className = "seg-title";
  heading.textContent = title;
  section.append(heading);
  const blocks = contentBlocks(source, true);
  for (const block of blocks) {
    if (block.img) {
      const image = document.createElement("img");
      image.alt = block.img.alt;
      section.append(image);
    } else if (block.html) {
      const element = document.createElement("div");
      element.className = "md";
      element.dataset.unitContent = "";
      element.innerHTML = block.html;
      section.append(element);
    }
  }
  root.append(section);
  return { root, blocks };
}

describe("reader markdown boundaries", () => {
  it("protects inline code and escapes HTML", () => {
    expect(renderInline("`a * b * c` <img src=x onerror=alert(1)>")).toContain("<code>a * b * c</code>");
    expect(renderInline("<b>x</b>")).toBe("&lt;b&gt;x&lt;/b&gt;");
  });
  it("does not parse decimal points as lists and supports all headings", () => {
    expect(renderMarkdown("3.14 是圆周率")).not.toContain("<ol>");
    expect(renderMarkdown("##### 标题")).toContain("<h6>标题</h6>");
  });
  it("keeps image-looking code as code and preserves unavailable images", () => {
    expect(contentBlocks("```\n![a](b)\n```", true)[0]?.html).toContain("![a](b)");
    expect(contentBlocks("![a](b)", false)[0]?.text).toBe("![a](b)");
    expect(renderMarkdown("| 甲 | 乙 |\n|---|---|\n| 1 | 2 |")).toContain("<table>");
  });
});

describe("search occurrence", () => {
  it("starts at the same occurrence as the backend offset", () => {
    const text = "要点一，间隔，要点二，间隔，要点三";
    const offset = Array.from(text.lastIndexOf("要点") === -1 ? [] : text).length - 4;
    expect(countOccurrencesBefore(text, "要点", offset)).toBe(2);
  });
  it("creates a UTF-16 DOM range at a later Unicode hit", () => {
    const root = document.createElement("div");
    root.innerHTML = '<section data-search-unit="1"><div data-unit-content>🙂目标甲，目标乙，目标丙</div></section>';
    const range = findInBlock(root, "目标", 1, 2);
    expect(range?.toString()).toBe("目标");
    expect(range?.startOffset).toBeGreaterThan(1);
  });
  it("computes raw placement once in the block without title conflation", () => {
    const raw = "重点，重点，\n\n![图](a.png)\n\n重点";
    const blocks = contentBlocks(raw, true);
    expect(blocks).toHaveLength(3);
    const afterImage = blocks.filter((block) => block.text?.includes("重点")).at(-1)!;
    expect(afterImage).toBeDefined();
    const withinBlock = countOccurrencesBefore(afterImage.text ?? "", "重点", 0);
    expect(withinBlock).toBe(0);
    const block = document.createElement("div");
    block.innerHTML = renderMarkdown(afterImage.text ?? "");
    document.body.append(block);
    const range = findRenderedRange(block, "重点", withinBlock);
    expect(range, JSON.stringify({ blocks, html: afterImage.html, text: block.textContent, native: afterImage.text })).not.toBeNull();
    expect(range?.startOffset).toBe(0);
    expect(range?.endOffset).toBe(2);
    const root = document.createElement("div");
    root.innerHTML = '<section data-search-unit="9"><h4 class="seg-title">概念</h4><div data-unit-content>概念正文</div></section>';
    expect(findInBlock(root, "概念", 9, 0)?.startContainer.parentElement?.tagName).toBe("H4");
  });
  it("maps a body offset after an image to the correct rendered text block", () => {
    const source = "前段目标\n\n![插图](images/a.png)\n\n后段目标，后段继续";
    const { root, blocks } = renderSearchUnit(source, "章节标题");
    const hit = source.lastIndexOf("目标");
    const sourceStart = Array.from(source.slice(0, hit)).length;
    const range = findSearchHitRange(root, "目标", 7, source, blocks, sourceStart, false);
    expect(range?.toString()).toBe("目标");
    expect(range?.startContainer.parentElement?.closest("[data-unit-content]")?.textContent).toContain("后段目标");
  });
  it("locates a title hit directly instead of using body occurrences", () => {
    const source = "目标正文一\n\n![插图](images/a.png)\n\n目标正文二";
    const title = "目标与目标";
    const { root, blocks } = renderSearchUnit(source, title);
    const sourceStart = Array.from(title.slice(0, title.lastIndexOf("目标"))).length;
    const range = findSearchHitRange(root, "目标", 7, source, blocks, sourceStart, true);
    expect(range?.toString()).toBe("目标");
    expect(range?.startContainer.parentElement?.tagName).toBe("H4");
    expect(range?.startOffset).toBe(title.lastIndexOf("目标"));
  });
});

describe("theme and input edge cases", () => {
  it("keeps an explicit light theme under system dark", () => {
    applyThemeToDom("light");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(isDarkTheme("light", true)).toBe(false);
    expect(isDarkTheme("system", true)).toBe(true);
  });
  it("Home at the beginning stays at offset zero", () => {
    installHomeEndKeys();
    const input = document.createElement("textarea");
    input.value = "\n第一行";
    document.body.append(input);
    input.focus();
    input.setSelectionRange(0, 0);
    input.dispatchEvent(new KeyboardEvent("keydown", { key: "Home", bubbles: true, cancelable: true }));
    expect(input.selectionStart).toBe(0);
  });
});

describe("vue component imports", () => {
  it("imports every Naive UI component tag used in templates", async () => {
    const { readdirSync, readFileSync, statSync } = await import("node:fs");
    const { join } = await import("node:path");
    const walk = (dir: string): string[] =>
      readdirSync(dir).flatMap((entry) => {
        const full = join(dir, entry);
        if (statSync(full).isDirectory()) return walk(full);
        return full.endsWith(".vue") ? [full] : [];
      });
    for (const file of walk("src")) {
      const source = readFileSync(file, "utf8");
      const tags = new Set(Array.from(source.matchAll(/<(n-[a-z0-9-]+)\b/g), (m) => m[1]));
      for (const tag of tags) {
        const pascal = tag
          .split("-")
          .map((part) => part[0].toUpperCase() + part.slice(1))
          .join("");
        expect(source, `${file} uses <${tag}> without importing ${pascal}`).toMatch(
          new RegExp(`\\b${pascal}\\b`),
        );
      }
    }
  });
  it("does not render knowledge-point tag pills above guided reading explanations", async () => {
    const { readFileSync } = await import("node:fs");
    const panel = readFileSync("src/components/AiAssistantPanel.vue", "utf8");
    expect(panel).not.toContain("kp-row");
    expect(panel).not.toContain("<n-tag");
  });
});

describe("router history and fallback route", () => {
  it("uses in-memory history instead of window.history", async () => {
    const { createAppRouter } = await import("./router");
    const router = createAppRouter();
    expect(router.options.history.base).toBe("");
    // 首次导航落在内存栈第 0 位：没有上一页（goBack 会退回 /library）
    await router.push("/library");
    expect(router.currentRoute.value.path).toBe("/library");
    expect(router.options.history.state.back).toBeUndefined();
    // 第二次导航把上一页记在内存 history.state.back，不再依赖 window.history.length
    await router.push("/settings");
    expect(router.options.history.state.back).toBe("/library");
    // 推入路由不写 WebView 原生 history（hash 不随路由变化）
    expect(window.location.hash).toBe("");
    // 内存栈回退只移动内部指针，不触发原生 history.back()
    const lengthBefore = window.history.length;
    router.back();
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(router.currentRoute.value.path).toBe("/library");
    expect(router.options.history.state.back).toBeUndefined();
    expect(window.history.length).toBe(lengthBefore);
    // 继续推入新页，上一页记录重新生效
    await router.push("/wrong");
    expect(router.options.history.state.back).toBe("/library");
  });

  it("redirects unknown paths to /today via catch-all route", async () => {
    const { createAppRouter, routes } = await import("./router");
    const fallback = routes.at(-1);
    expect(fallback).toEqual({ path: "/:pathMatch(.*)*", redirect: "/today" });
    const router = createAppRouter();
    await router.push("/no-such-page/deep");
    expect(router.currentRoute.value.path).toBe("/today");
    expect(router.currentRoute.value.matched.length).toBeGreaterThan(0);
    expect(router.currentRoute.value.redirectedFrom?.path).toBe("/no-such-page/deep");
    await router.push("/reading/12/extra?x=1");
    expect(router.currentRoute.value.path).toBe("/today");
  });
});

describe("browser back/forward navigation guard", () => {
  const settle = () => new Promise((resolve) => setTimeout(resolve, 20));

  function spyBack(router: { back: () => void }): () => number {
    let calls = 0;
    const realBack = router.back.bind(router);
    router.back = () => {
      calls += 1;
      realBack();
    };
    return () => calls;
  }

  it("side button 3 / BrowserBack go back with /library fallback and no duplicate jump on /library", async () => {
    const { navigateBackWithFallback, createAppRouter } = await import("./router");
    const { installNavGuard } = await import("./nav-guard");
    const router = createAppRouter();
    const backCalls = spyBack(router);
    const uninstall = installNavGuard(() => navigateBackWithFallback(router));
    try {
      // 栈底（首次导航到 /reading/1）：侧键 3 兜底到 /library
      await router.push("/reading/1");
      expect(router.options.history.state.back).toBeUndefined();
      const down = new MouseEvent("mousedown", { button: 3, bubbles: true, cancelable: true });
      document.body.dispatchEvent(down);
      expect(down.defaultPrevented).toBe(true);
      await settle();
      expect(backCalls()).toBe(0);
      expect(router.currentRoute.value.path).toBe("/library");

      // 有上一页：走 router.back()
      await router.push("/settings");
      await router.push("/wrong");
      expect(router.options.history.state.back).toBe("/settings");
      const backDown = new MouseEvent("mousedown", { button: 3, bubbles: true, cancelable: true });
      document.body.dispatchEvent(backDown);
      expect(backDown.defaultPrevented).toBe(true);
      await settle();
      expect(backCalls()).toBe(1);
      expect(router.currentRoute.value.path).toBe("/settings");

      // 已在 /library 且无上一页（首次导航就在 /library）：不做多余跳转
      const fresh = createAppRouter();
      await fresh.push("/library");
      expect(fresh.options.history.state.back).toBeUndefined();
      navigateBackWithFallback(fresh);
      await settle();
      expect(fresh.currentRoute.value.path).toBe("/library");
    } finally {
      uninstall();
    }
  });

  it("BrowserBack goes back if possible and falls back to /library at stack bottom", async () => {
    const { navigateBackWithFallback, createAppRouter } = await import("./router");
    const { installNavGuard } = await import("./nav-guard");
    const router = createAppRouter();
    const uninstall = installNavGuard(() => navigateBackWithFallback(router));
    try {
      await router.push("/reading/1");
      expect(router.options.history.state.back).toBeUndefined();
      const keyEvent = new KeyboardEvent("keydown", { key: "BrowserBack", bubbles: true, cancelable: true });
      document.body.dispatchEvent(keyEvent);
      expect(keyEvent.defaultPrevented).toBe(true);
      await settle();
      expect(router.currentRoute.value.path).toBe("/library");
      // 现在 /library 的上一页是 /reading/1：BrowserBack 应回退到 /reading/1
      expect(router.options.history.state.back).toBe("/reading/1");
      const keyEvent2 = new KeyboardEvent("keydown", { key: "BrowserBack", bubbles: true, cancelable: true });
      document.body.dispatchEvent(keyEvent2);
      expect(keyEvent2.defaultPrevented).toBe(true);
      await settle();
      expect(router.currentRoute.value.path).toBe("/reading/1");
    } finally {
      uninstall();
    }
  });

  it("swallows mouse/tablet side buttons (3/4) on mousedown, mouseup and auxclick", async () => {
    const { installNavGuard } = await import("./nav-guard");
    const uninstall = installNavGuard(() => {});
    try {
      for (const type of ["mousedown", "mouseup", "auxclick"] as const) {
        for (const button of [3, 4]) {
          const e = new MouseEvent(type, { button, bubbles: true, cancelable: true });
          document.body.dispatchEvent(e);
          expect(e.defaultPrevented, `${type} button=${button}`).toBe(true);
        }
        for (const button of [0, 1, 2]) {
          const e = new MouseEvent(type, { button, bubbles: true, cancelable: true });
          document.body.dispatchEvent(e);
          expect(e.defaultPrevented, `${type} button=${button}`).toBe(false);
        }
      }
    } finally {
      uninstall();
    }
  });

  it("swallows BrowserBack / BrowserForward keys only", async () => {
    const { installNavGuard } = await import("./nav-guard");
    const uninstall = installNavGuard(() => {});
    try {
      for (const key of ["BrowserBack", "BrowserForward"]) {
        const e = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
        document.body.dispatchEvent(e);
        expect(e.defaultPrevented, key).toBe(true);
      }
      const normal = new KeyboardEvent("keydown", { key: "a", bubbles: true, cancelable: true });
      document.body.dispatchEvent(normal);
      expect(normal.defaultPrevented).toBe(false);
    } finally {
      uninstall();
    }
  });

  it("does not trigger a second back on mouseup/auxclick after a side-button mousedown", async () => {
    const { installNavGuard } = await import("./nav-guard");
    let backActions = 0;
    const uninstall = installNavGuard(() => {
      backActions += 1;
    });
    try {
      const down = new MouseEvent("mousedown", { button: 3, bubbles: true, cancelable: true });
      document.body.dispatchEvent(down);
      expect(down.defaultPrevented).toBe(true);
      expect(backActions).toBe(1);
      for (const type of ["mouseup", "auxclick"] as const) {
        const e = new MouseEvent(type, { button: 3, bubbles: true, cancelable: true });
        document.body.dispatchEvent(e);
        expect(e.defaultPrevented, type).toBe(true);
      }
      expect(backActions).toBe(1);
      // 前进键只拦截、不触发回退
      const forwardDown = new MouseEvent("mousedown", { button: 4, bubbles: true, cancelable: true });
      document.body.dispatchEvent(forwardDown);
      expect(forwardDown.defaultPrevented).toBe(true);
      const forwardKey = new KeyboardEvent("keydown", { key: "BrowserForward", bubbles: true, cancelable: true });
      document.body.dispatchEvent(forwardKey);
      expect(forwardKey.defaultPrevented).toBe(true);
      expect(backActions).toBe(1);
    } finally {
      uninstall();
    }
  });
});

describe("main scroll reset on route change", () => {
  it("resets NLayoutContent instance, root el, inner scroll containers and window", async () => {
    const { resetMainScroll } = await import("./main-scroll");
    const root = document.createElement("div");
    const outer = document.createElement("div");
    outer.className = "n-layout-scroll-container";
    const inner = document.createElement("div");
    inner.className = "n-layout-scroll-container";
    outer.append(inner);
    root.append(outer);
    document.body.append(root);
    // 模拟各层浏览器实现：scrollTo 与直接写 scrollTop 都记录
    for (const el of [root, outer, inner]) {
      (el as HTMLElement & { scrollTo: (o: ScrollToOptions) => void }).scrollTo = () => {
        el.scrollTop = 0;
      };
    }
    outer.scrollTop = 900;
    inner.scrollTop = 1200;
    root.scrollTop = 600;

    let instanceScrolled: ScrollToOptions | null = null;
    let windowScrolled: ScrollToOptions | null = null;
    const main = {
      scrollTo: (o: ScrollToOptions) => {
        instanceScrolled = o;
      },
      $el: root,
    };
    const win = {
      scrollTo: (o: ScrollToOptions) => {
        windowScrolled = o;
      },
    };
    resetMainScroll(main, win);

    expect(instanceScrolled).toEqual({ top: 0 });
    expect(root.scrollTop).toBe(0);
    expect(outer.scrollTop).toBe(0);
    expect(inner.scrollTop).toBe(0);
    expect(windowScrolled).toEqual({ top: 0 });
  });

  it("hooks resetMainScroll into the route transition and the fullPath watcher in App.vue", async () => {
    const { readFileSync } = await import("node:fs");
    const app = readFileSync("src/App.vue", "utf8");
    expect(app).toContain('@before-enter="resetMainScroll"');
    expect(app).toContain('name="page-fade"');
    expect(app).toContain('mode="out-in"');
    expect(app).toContain("n-layout-scroll-container");
    expect(app).toContain("() => route.fullPath");
    // resetMainScroll 在 App.vue 中接入 mainRef（NLayoutContent 实例）
    expect(app).toMatch(/resetMainScrollImpl\(mainRef\.value\)/);
  });

  it("resets scroll containers found through querySelectorAll", async () => {
    const { resetMainScroll } = await import("./main-scroll");
    const root = document.createElement("div");
    const c1 = document.createElement("div");
    c1.className = "n-layout-scroll-container";
    c1.scrollTop = 500;
    const c2 = document.createElement("div");
    c2.className = "n-layout-scroll-container";
    c2.scrollTop = 700;
    root.append(c1, c2);
    document.body.append(root);
    resetMainScroll({ $el: root }, { scrollTo: () => {} });
    expect(c1.scrollTop).toBe(0);
    expect(c2.scrollTop).toBe(0);
  });
});
