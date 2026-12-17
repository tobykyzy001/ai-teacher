# AI 伴读 —— 代码审查报告与后续完善规划

> **审查日期**：2026-11-28
> **审查范围**：全仓约 20,000 行核心代码（Rust 后端 `src-tauri/src/`、Vue 3 / TypeScript 前端 `src/`、Tauri 与 Vite 配置、CI 流水线及 `ROADMAP.md` / `AGENTS.md`）
> **修复结果（2026-11-28）**：所列 `FIX-01` ~ `FIX-28` 已完成，详见 [fix-report.md](fix-report.md)；本文件其余内容保留为修复前的审查基线。
> 
> **验证基线**：
> - `cargo test`：164 项离线单元测试通过（另有 3 项本地回环 TCP 测试在无网络沙盒下跳过，真实本机可全量验证）
> - `cargo clippy --all-targets`：发现 18 条告警（`lib` 7 条、`lib test` 11 条、`tests` 1 条），其中包含测试代码潜在 UTF-8 切片越界风险
> - 前端：仓库无前端单元/组件测试；CI 仅配置了 `v*` tag 发版流，无 PR/push 校验且发版前未跑 `cargo test`

---

## 总览

整体来看，项目业务闭环清晰（导入 → 章级领读 → 单元做题 → 错题本 → SM-2 复习 → WebDAV 备份），Rust 后端的核心业务流已做到脱离 Tauri 运行时的 `*_impl` 可测设计，视觉令牌与 Apple HIG 材质体系也非常完整。

但在跨端（macOS / Windows / iOS）、WebDAV 跨厂商兼容、并发竞态、复杂边界输入（重切分、长章、代码块、暗色主题）以及大文件性能方面，存在一批**可稳定复现的真实缺陷**。统计如下：

| 严重级别 | 数量 | 核心影响面 |
| --- | --- | --- |
| **P0（高危）** | 10 项 | 跨厂商 WebDAV 不可用、自动同步丢正文、iOS 阅读页无退出入口、暗色下无法切浅色主题、重切分撤销乱序/Panic、流式串章、重新出题失败丢进度 |
| **P1（中危）** | 14 项 | WebDAV 恢复先改盘后验库、探测文件未删除、脏标记竞态、Markdown/EPUB 解析边界、单选判分误判、同步命令阻塞主线程、高频重解析源文件 |
| **P2（低危 / 卫生）** | 6 大类 | CSP/凭据权限加固、API 契约边界、大文件与模板重复、版本不一致、空目录/冗余代码、Clippy 告警与 CI 缺失 |

---

## 一、代码问题详细分析

### P0 — 高优先级（功能失效 / 数据损坏 / 严重交互阻塞）

#### 1. WebDAV 列表解析硬编码 `<d:response`，非坚果云服务端返回空列表
- **位置**：[sync.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L271-L276)
- **现象**：虽然 `tag_text` 兼容了 `d:` / `D:` / 无前缀三种命名空间，但 `parse_prop_list` 第 273 行写死了 `xml.split("<d:response")`。Nextcloud、ownCloud、群晖、Apache `mod_dav`、InfiniCLOUD 等标准 WebDAV 服务端常见 `<D:response>`、`<response>` 或 `<dav:response>`，在这些服务上「查看远端」会直接返回空列表（即使备份已上传成功），与“支持任意 WebDAV 服务”的定位冲突。
- **修复建议**：项目已在 `Cargo.toml` 引入 `quick-xml`，建议改用 `quick-xml` 按 `local_name`（忽略命名空间前缀）解析 `response` / `href` / `getcontentlength` / `getlastmodified`。

#### 2. WebDAV 自动同步与设置页承诺不符：导入/删书从未自动同步 `books/`
- **位置**：[SettingsView.vue](file:///Users/zj/Coding/ai-teacher/src/views/SettingsView.vue#L188-L190)、[auto-sync.ts](file:///Users/zj/Coding/ai-teacher/src/auto-sync.ts#L45-L50)、[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L1400-L1420)
- **现象**：设置页明确告知用户“导入或删除书时另传整包（含书籍正文与插图）”，但前端 `auto-sync.ts` 始终只调 `api.syncAutoFlush()`，而后端 `sync_auto_flush` 始终只调用 `upload_db_only()`。用户在设备 A 导入新书后开启自动同步，远端只有 `ai-teacher-db.zip` 更新了新书记录，设备 B 恢复后书架出现新书但点开即报「无法读取单元内容」（`tests/webdav_real_data.rs` 第 138 行也印证了该风险）。
- **修复建议**：在后端维护独立的 `books_dirty: AtomicBool`（或前端区分书库变更命令 `import_book` / `remove_book` / `resplit_unit` / `undo_resplit`），脏时由 `sync_auto_flush` 走 `upload_full`，或明确拆分为增量书籍同步 + `db` 快照。

#### 3. 手机端阅读页无任何返回/导航入口
- **位置**：[App.vue](file:///Users/zj/Coding/ai-teacher/src/App.vue#L137)、[ReadingView.vue](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue#L93-L95)
- **现象**：手机断点（`≤820px`，如 iPhone）下侧边栏不渲染，且 `App.vue` 刻意在阅读路由隐藏底部 Tab 栏（`v-if="isMobile && !isReadingRoute"`）；同时 `ReadingView.vue` 以“侧栏已有书架入口”为由移除了返回按钮。结果 iOS/手机端进入阅读页后**没有任何返回书架或首页的按钮**，用户只能滚到文末点「去闯关做题」再绕路退出，或杀进程重启。
- **修复建议**：在 `isNarrow`（`≤820px`）下的顶部 sticky running head 左侧补回返回按钮（`‹ 返回` 或图标钮，与右侧 `Aa` 对称），并同步支持 iOS 边缘右滑返回（注意与翻章手势区分起始区域）。

#### 4. 系统暗色模式下无法手动切换到「纸白（light）」主题，且组件与底色错位
- **位置**：[theme-mode.ts](file:///Users/zj/Coding/ai-teacher/src/theme-mode.ts#L81-L85)、[style.css](file:///Users/zj/Coding/ai-teacher/src/style.css#L305-L307)
- **现象**：`applyThemeToDom("light")` 会执行 `root.removeAttribute("data-theme")`；然而 `style.css` 的暗色媒体查询选择器为 `:root:not([data-theme]), :root[data-theme="system"]`。当 macOS/iOS 处于系统深色模式时，用户手动选择「纸白」会移除 `data-theme`，反而命中 `:root:not([data-theme])` 的深色 CSS 变量；同时 Pinia 的 `isDark` 为 `false`，导致 Naive UI 按浅色渲染、页面 CSS 变量走深色，出现白卡片配白字/黑底的严重错位。
- **修复建议**：将 `applyThemeToDom("light")` 改为显式写入 `data-theme="light"`（或从 `@media (prefers-color-scheme: dark)` 中移除 `:root:not([data-theme])`，仅保留 `:root[data-theme="system"]`）。

#### 5. 多个小节先后拆分后，撤销拆分会破坏全书单元顺序
- **位置**：[db/split.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db/split.rs#L401-L420)
- **现象**：`undo_resplit` 使用 `unit_revisions.original_idx`（拆分前记录的旧索引）与当前全书活跃单元的 `row.idx` 比较来决定原小节放回的位置。若在 `u1` 拆分之后，位于 `u1` 之前的 `u0` 也进行了拆分，所有后续小节的 `idx` 都会增大；此时撤销 `u1` 时，旧 `original_idx` 会把 `u1` 插到 `u0` 的子小节中间，彻底打乱书籍章节顺序。
- **修复建议**：`u1` 作为首子小节本身就停留在当前活跃列表的正确槽位上，删除 `ids[1..]` 后直接按 `active(c, book_id)` 现有顺序 `reindex` 即可，无需依赖过期的 `original_idx`。

#### 6. 长章自动拆段（「续」）中重切分导致子小节归属分裂，Debug 撤销触发 Panic
- **位置**：[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L1104-L1124)、[db/split.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db/split.rs#L275-L283) & [L395-L400](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db/split.rs#L395-L400)
- **现象**：超 3 万字长章被 `group_units_into_chapters` 拆段后，`scope.chapter_title` 会带上 `（续）` 后缀，而 `save_chapter_snapshot` 存进 `unit_chapter_overrides` 的是原始大节名（无 `（续）`）。随后 `db.resplit_unit` 对首子小节执行 `ON CONFLICT DO NOTHING`（保留旧名）、对后续子小节写入 `scope.chapter_title`（带 `（续）`），导致同一小节拆出的子项被分进两个不同章节；且撤销时 `debug_assert_eq!(retained_chapter, chapter)` 直接 Panic。
- **修复建议**：重切分与 `save_chapter_snapshot` 统一使用原始大节名（`book_unit_group_titles` / `unit_chapter_overrides` 中该单元的归属标题），不要把 `group_units_into_chapters` 的展示标题 `（续）` 写回归属表；并将 `save_chapter_snapshot` 与 `resplit_unit` 合并进同一事务，避免拆分失败却残留全书快照。

#### 7. 跨平台恢复备份路径解析只认正斜杠 `books/`，Windows ↔ macOS/iOS 互恢复失效
- **位置**：[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L23-L34)、[db/split.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db/split.rs#L73-L85)、[study.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/study.rs#L120-L132)
- **现象**：三处路径重定位代码全部硬编码 `stored.find("books/")` 且各自复制了一遍。Windows 端入库的 `content_path` / `source_path` 含反斜杠（如 `...\books\1\unit_0.txt`），经 WebDAV 恢复到 macOS 或 iOS 后 `find("books/")` 返回 `None`，全部正文和封面加载失败。
- **修复建议**：抽成统一公共函数，先将 `\` 统一归一化为 `/` 再定位 `books/`，并按平台路径拼接；长远更推荐数据库直接存储相对路径（`books/<id>/unit_0.txt`）。

#### 8. 桌面端全局拖拽拦截缺少 `n-switch` 等交互元素豁免，且未捕获 `startDragging()` 异常
- **位置**：[main.ts](file:///Users/zj/Coding/ai-teacher/src/main.ts#L17-L20) & [L81-L82](file:///Users/zj/Coding/ai-teacher/src/main.ts#L81-L82)
- **现象**：`DRAG_SAFE_SELECTOR` 未包含 `.n-switch`、`[role=switch]`、`.n-radio`、`.n-checkbox`、`.n-modal`、`.n-drawer`、`.n-popover`、`.n-dropdown-menu`、`label`、`[contenteditable]`。Naive UI 的开关（如设置页 3 个 `NSwitch`）和单选框基于 `<div role="switch">` / `<div class="n-radio">` 渲染，桌面端点击会被 `onMouseDown` 拦截并触发 `e.preventDefault(); startDragging()`；同时 `startDragging()` 未加 `.catch()`，在 iOS 或无窗体环境下每次点空白处都会产生未捕获的 Promise Rejection。
- **修复建议**：补全交互元素与弹层白名单选择器（含 `[role=switch]`, `[role=checkbox]`, `[role=radio]`, `.n-switch`, `.n-radio`, `.n-checkbox`, `.n-modal`, `.n-drawer`, `.n-popover` 等），并给 `startDragging()` 加上 `.catch(() => {})`。

#### 9. 阅读页流式领读/答疑切换章节无竞态隔离，旧章节输出串写到新章节
- **位置**：[ReadingView.vue](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue#L667-L714)、[L817-L865](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue#L817-L865)、[L952-L971](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue#L952-L971)
- **现象**：`load()`、`startReading()`、`onAsk()`、`askRound()` 均无请求代数（generation）校验，且 `resetState()` 未复位 `reading` / `asking` / `askStreaming`。在领读流式输出中途翻到下一章后，旧请求的 `onDelta` 会继续往新章节的 `explainText` 追加，结束后还会把新章节的 `session` 覆盖掉并把新章节单元状态改成 `reading`。快速连续翻章时 `load()` 也可能后发先至覆盖当前章节。
- **修复建议**：引入 `chapterGeneration` 计数器（与现有 `searchJumpGeneration` 同模式），翻章/卸载时递增，所有异步回调与 `onDelta` 检查代数不匹配即丢弃；同时后端支持取消（或至少前端丢弃过期流回调）。

#### 10. 重新出题先退役旧题并清空完成度再调 LLM，失败时永久丢失当前批次
- **位置**：[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L497-L514)
- **现象**：`regenerate_quiz_impl` 在调用 LLM 出题前，就先把旧题写入 `quiz_batches` 退役，并把已完成的单元状态回退为 `reading`、清空 `mastery`。一旦 LLM 超时、限流或返回非法 JSON，用户原本完成的单元进度和旧题批次已经被破坏且无法恢复。
- **修复建议**：改为先调用 LLM 生成并完成 `normalize_quiz` 校验，确认拿到有效新题后，再在单个 SQLite 事务内原子执行「退役旧批次 → 插入新题 → 重置单元状态」。

---

### P1 — 中优先级（逻辑缺陷 / 体验瑕疵 / 性能与健壮性）

#### 11. WebDAV 恢复先覆写本地 `books/` 再校验数据库，且不清理孤儿文件
- **位置**：[sync.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L643-L689)
- **问题**：
  1. `restore_from_bytes` 先执行 `merge_books` 覆写本地 `books/` 里的 `unit_*.txt`，之后才调 `db.restore_from_file` 校验数据库结构。若备份库结构不兼容被拒绝，本地 `books/` 已被污染。
  2. `merge_books` 对非 `unit_*` 文件采用 `!target.exists()` 跳过，且不删除已移除的书目录；当两台设备同一 `book_id` 对应不同书籍时，旧书的 `cover.*`、`images/`、源 EPUB 会残留并混入新书目录。
- **修复建议**：先校验并恢复数据库（或先只读校验备份库 SCHEMA 通过后再动文件）；完整恢复（`includes_books = true`）时用临时目录替换整套 `books/`（保留备份前目录以便失败回滚）。

#### 12. WebDAV 探测文件未删除 + 远端快照排序按星期字典序
- **位置**：[sync.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L603-L604) & [L704-L705](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L704-L705)
- **问题**：
  1. `test_connection` 注释写着“清理探测文件”，实际代码却是 `let _ = store.get(probe).await;`（多做了一次无意义的 GET），`.ai-teacher-probe` 永远留在用户网盘里。
  2. `list_remote` 对 HTTP `Last-Modified`（RFC 2822 格式，如 `"Mon, 03 Nov 2026 ..."`）做字符串倒序排序，实际是按英文星期首字母（`Wed > Tue > ... > Fri`）排序而非时间倒序。
- **修复建议**：为 `RemoteStore` 补齐 `delete` 方法（HTTP `DELETE`）；快照排序改用 `chrono::DateTime::parse_from_rfc2822`（或优先按 `manifest.created_at` 的 RFC 3339）比较。

#### 13. 自动同步脏标记竞态与退出前异步上传丢失
- **位置**：[sync.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L568)、[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L1405-L1418)、[auto-sync.ts](file:///Users/zj/Coding/ai-teacher/src/auto-sync.ts#L70-L77)
- **问题**：
  1. `sync_auto_flush` 先 `take_dirty()` 清零再上传，但上传完成后 `sync::upload` 第 568 行又调了一次 `db.clear_dirty()`。如果用户在上传进行期间完成了新的答题/复习，这次新写入设置的 `dirty` 会在旧上传完成时被误清，导致丢失自动同步。
  2. `beforeunload` 内触发的异步 `invoke` + 网络 PUT 在窗口关闭时通常来不及完成即被 WebView 销毁；且手动备份与自动同步之间缺少互斥锁，可能并发 PUT 同一远端文件。
- **修复建议**：将 `dirty` 改为单调递增的 `AtomicU64` 版本号（记录上传开始前的 `seq`，仅当上传完成时仍等于 `seq` 才视为干净）；后端增加 `tokio::sync::Mutex` 串行化同步动作；桌面退出补传改用 Tauri 窗口 `onCloseRequested` 钩子等待 flush（带短超时）。

#### 14. 备份恢复与删书后未同步清理前端缓存状态
- **位置**：[SettingsView.vue](file:///Users/zj/Coding/ai-teacher/src/views/SettingsView.vue#L512-L519)、[LibraryView.vue](file:///Users/zj/Coding/ai-teacher/src/views/LibraryView.vue#L188-L202)
- **问题**：
  1. `syncRestore` 成功后只弹提示，未重置/刷新 `useLibraryStore`（错题本等页面读缓存仍显示旧书单），也未清理 `localStorage["ai-teacher:last-reading"]`。
  2. `LibraryView` 删除书籍后未检查并清理指向该书单元的 `ai-teacher:last-reading`，用户点击侧栏「继续阅读」会跳到已删除单元报错。
- **修复建议**：恢复成功后调用 `library.load(true)` 并清除 `last-reading`；删书后若 `last-reading` 属于被删书籍（或进入失败）自动清理。

#### 15. `undo_resplit` 回滚快照误用归档原文，失败回滚会写坏首子小节文件
- **位置**：[db/split.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db/split.rs#L355-L360)
- **问题**：记录文件回滚快照时，SQL 对 `unit_id` 联查了 `unit_revisions.content`（它是**未拆分前的整段原文**，而不是首子小节当前磁盘上的分段内容）。若后续步骤或 `tx.commit()` 失败，事务回滚后数据库仍处于“已拆分”状态，但 `restore_files` 会把整段原文写进首子小节文件，导致内容重复且与子小节重叠。
- **修复建议**：文件快照一律直接从磁盘 `read_at(c, &content_path)` 读取当前真实内容，不读取 `unit_revisions.content`。

#### 16. Markdown 解析未识别围栏代码块，代码块内 `# ` 注释会被误切为章节
- **位置**：[ingest.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L113-L123)
- **问题**：`parse_markdown` 仅判断 `line.starts_with("# ")`，未跟踪 ```` ``` ```` / `~~~` 围栏代码块状态（而同文件的 `strip_exercises` 已正确处理）。导入 Python/Shell/YAML 技术书籍时，代码块里的 `# 注释` 会把代码块劈成两半并凭空多出大量虚假章节。
- **修复建议**：复用/抽离围栏代码块状态机，代码块内忽略标题切分与空行分段。

#### 17. EPUB 目录相对路径基准错误、嵌套标签截断及 `<pre>` 换行丢失
- **位置**：[ingest.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L533-L546)、[L948](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L948)、[L1028-L1053](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L1028-L1053)、[L1144-L1156](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L1144-L1156)
- **问题**：
  1. `parse_ncx` / `parse_nav` 解析目录链接时以 `opf_dir` 而非 NCX/NAV 文件自身所在目录为基准，当 `nav.xhtml` 位于子目录（如 `OEBPS/xhtml/nav.xhtml`，Pandoc/Calibre 常见结构）时路径拼接错误，目录标题回退失准。
  2. `parse_nav` / `parse_ncx` 在首个 `Event::Text` 就结束标题采集，若目录含 HTML 实体（`&amp;`）或内嵌 `<span>`，标题会被截断。
  3. `xhtml_to_paragraphs` 全局开启 `trim_text(true)` 且将所有文本节点以空格拼接，导致 `<pre>` 代码块换行全丢失、`<h1..h6>` 丢失标题层级、`skip_depth` 未防下溢（孤立 `</style>` 可使 `skip_depth = -1` 导致后续整章正文丢失）。
- **修复建议**：传入 `parent_dir(&ncx_path)` / `parent_dir(&nav_path)`；在 `End(b"a")` / `End(b"text")` 闭合时再提交累积文本；对 `<pre>` 保留换行、对 `<h1..h6>` 保留 Markdown `#` 前缀、`skip_depth = skip_depth.saturating_sub(1)`。

#### 18. 单选判分 `grade_mcq` 仅取首字母导致误判，`normalize_quiz` 未校答案合法性
- **位置**：[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L663-L668) & [L715-L722](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L715-L722)、[llm.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/llm.rs#L872-L905)
- **问题**：`leading_letter` 只要字符串首字符是英文字母就返回该字母。当选项以英文开头或用户自由输入任意同首字母文本（如答案是 `A`，用户输入 `"Anything"`）时会被判对；另外 `normalize_quiz` 未校验单选题 `answer` 是否确实命中 4 个选项之一（模型返回 `"E"` 也能入库）。
- **修复建议**：`leading_letter` 仅识别单独 1 个选项字母（`A`–`D`）或紧跟 `.` / `、` / `)` / `）` / 空白的前缀字母；`normalize_quiz` 校验 MCQ 答案可映射到 4 个选项之一。

#### 19. 今日页复习弹窗：IME 组词二次点击 + 关窗半提交状态不一致
- **位置**：[TodayView.vue](file:///Users/zj/Coding/ai-teacher/src/views/TodayView.vue#L169-L177) & [L294-L309](file:///Users/zj/Coding/ai-teacher/src/views/TodayView.vue#L294-L309)
- **问题**：
  1. 「提交答案」按钮仍写着 `:disabled="!answer.trim()"` 且未绑 `@mousedown="commitComposingInput"`，违背项目已总结的中文输入法规范，组词未上屏时需点两次。
  2. 错题复习分为两步：先调 `submitAnswer`（判分 + 答错时 `reset_review_item_wrong` 改 `due_date` 为明天但不降 `ease`），点「继续」后才调 `submitReview`（更新 SM-2 调度 + 记 `learning_log`）。若用户在看到判分后直接点 X / ESC 关闭弹窗，答对时复习项未推进、答错时未降 `ease` 且未计入今日已复习数但条目已从今日列表消失。
- **修复建议**：移除 `:disabled` 并统一绑定 `commitComposingInput`；在 `onGrade` 判分成功后立即自动提交该复习项的 SM-2 调度（或由后端提供原子化的复习答题命令），「继续」仅负责切换下一条。

#### 20. 学习目标修改周期不重置起始日；当日完成做题后目标配额动态回缩
- **位置**：[db.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/db.rs#L438-L440)、[study.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/study.rs#L176-L201)
- **问题**：
  1. `set_learning_goal` 的 `ON CONFLICT DO UPDATE` 只更新 `weeks` 和 `updated_at`，不更新 `started_date`。若几周前设过目标现在重设，剩余天数仍按旧起始日扣减（甚至直接卡在 1 天），与 UI 文案“目标从今天起计算”矛盾。
  2. `daily_target` 直接按当前 `remaining_units / days_left` 向上取整。当用户当天做完某节题使其变为 `done` 后，`remaining_units` 立刻减 1，可能触发 `daily_target` 当场掉 1（例如原本 `0/2`，做完 1 节后直接变成 `1/1` 完成）。
- **修复建议**：重设目标时同步更新 `started_date = excluded.started_date`；计算 `daily_target` 时将今日已变为 `done` 的 `goal_completions` 单元加回基数再均摊。

#### 21. 阅读页渲染与交互细节缺陷集合
- **位置**：[ReadingView.vue](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue)、[search-jump.ts](file:///Users/zj/Coding/ai-teacher/src/search-jump.ts)
- **具体问题**：
  1. **搜索高亮样式失效**（`ReadingView.vue:1150`）：`mark.native-search` 写在 `<style scoped>` 中，动态创建的 `<mark>` 无 `data-v-*` 属性，导致样式完全不生效、退回浏览器刺眼亮黄（夜黑主题下几乎不可读）→ 应改为 `:deep(mark.native-search)`。
  2. **搜索跳转始终只高亮首次命中**（`search-jump.ts:50-61`）：路由传了 `start`，但 `findSearchRange` 完全未使用偏移量，单元内多次出现同一关键词时点击第 N 条命中总跳回第 1 处；且 `before + query.length` 未按实际匹配子串 UTF-16 长度计算。
  3. **划词弹窗「追问」无对话历史**（`ReadingView.vue:952-971`）：界面引导“就这段内容继续追问…”，但每次只把当前 `q` 发给后端，不带 `askRounds` 历史，AI 完全不记得上一轮回答了什么。
  4. **翻章冷却时间戳混用**（`ReadingView.vue:781, 810`）：`onWheel` 用 `e.timeStamp`（毫秒自页面加载），`onTouchEnd` 用 `Date.now()`（Unix 纪元毫秒）。混用触屏后 `swipeLockedUntil` 变成 `1.79e12`，触控板翻章从此永久失效。
  5. **手写 Markdown 渲染边界问题**（`ReadingView.vue:598, 1020-1027, 1106, 1130`）：
     - `renderInline` 先替换 `**`/`*` 再替换行内 `` `code` ``，导致代码里的乘号/指针/解包（如 `` `a * b * c` ``）被破坏成 `<em>`；
     - 有序列表正则 `/^\d+\s*[.、)]\s*(.+)$/` 未要求 `.` 后有空白，会将 `"3.14 是圆周率"` 误渲染成 `<ol><li>14 是圆周率</li></ol>`；
     - 标题正则只匹配 `#{1,4}`，五/六级标题原样裸露；
     - `contentBlocks` 逐行匹配 `![alt](name)` 时不跳过代码块，且非 EPUB 文档中 `chapter.images_dir` 为空时直接丢弃图片行。
  6. **非响应式尺寸**：`drawerHeight` 依赖非响应式的 `window.innerHeight`，旋转屏幕或缩放窗口不更新；`ReadingView` 900px 断点与 `App.vue` 820px 断点区间（821–900px）行为需对齐。

#### 22. LLM 客户端可靠性与性能隐患
- **位置**：[llm.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/llm.rs#L247-L456) & [L578-L598](file:///Users/zj/Coding/ai-teacher/src-tauri/src/llm.rs#L578-L598)
- **具体问题**：
  1. **每次请求新建 `reqwest::Client`**（第 247、350 行，含 `sync.rs:93`），无法复用 TCP/TLS 连接池。
  2. **流式总超时 120s 截断长响应**：`.timeout(120s)` 限制整条 SSE 响应总时长而非空闲读超时，深入领读或慢模型容易中途断流。
  3. **SSE 尾行无换行符时丢数据**：连接 EOF 时未处理 `pending` 中残留的最后一行。
  4. **思考参数拒绝未做请求级缓存**：不认 `reasoning_effort` 的模型虽只提示一次，但后续每次调用仍先发带参请求吃 400 再重试，徒增一倍往返耗时。
  5. **首次流式完全失去流式体验**：未知模型首次调用时 `AnswerFilter` 为探测是否内联 `</think>` 会缓存整段响应直到流结束才一次性放出；且书内正文若提及 `</think>` 会误截断正常内容。
  6. **默认深度回退错位**：`READING_DEPTH_PROMPTS[0]` 是 `"concise"` 而非默认 `"standard"`，未知值会错误回退到简明模式。

#### 23. 同步命令阻塞主线程、高频重解析大文件与内存峰值过高
- **位置**：[commands.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L176-L222)、[L407-L411](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L407-L411)、[L976-L1055](file:///Users/zj/Coding/ai-teacher/src-tauri/src/commands.rs#L976-L1055)、[sync.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L354) & [L498](file:///Users/zj/Coding/ai-teacher/src-tauri/src/sync.rs#L498)
- **具体问题**：
  1. **主线程阻塞**：`import_book`、`get_book_detail`、`get_chapter_content`、`search_book`、`list_books` 等均是同步 `#[tauri::command]`。在 Tauri v2 中非 `async` 命令运行在主线程上，导入或打开大 PDF/EPUB 会导致整个界面假死。
  2. **反复全量重解析源文件**：只要未做过手动重切分，`book_unit_group_titles` 在每次打开书详情、翻章、提问、搜索、跳过章时都会重新从磁盘读取并**完整解析整本 EPUB/PDF**，且 `measure_book_units` 会逐个读取全书所有 `unit_*.txt` 仅为了数字符数。
  3. **章领读后置串行卡顿**：`start_chapter_reading_impl` 在流式输出完毕后，对章内每个小节串行发起「提炼知识点 + 生成摘要」2 次 LLM 请求（5 节即 10 次串行等待），前端流结束却仍转圈数十秒。
  4. **整包备份双倍常驻内存（iOS 易 OOM）**：`build_backup` 在内存 `Vec<u8>` 中构建完整 zip，`unpack_backup` 又对整个字节片 `bytes.to_vec()` 复制一份。含多本 PDF/EPUB 时内存峰值极易突破移动端限制。

#### 24. PDF 全局 Panic Hook 竞态与导入路径边界问题
- **位置**：[ingest.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L198-L238)、[L1747-L1754](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L1747-L1754)、[L1796-L1824](file:///Users/zj/Coding/ai-teacher/src-tauri/src/ingest.rs#L1796-L1824)
- **具体问题**：
  1. `std::panic::take_hook()` / `set_hook()` 改动进程全局状态且无互斥锁，并发调用或其它线程 panic 时会出现竞态。
  2. `normalize_import_path` 对普通非 `file:` 路径也做了 `percent_decode`（文件名自带 `%20` 等会找不到文件），且未处理 Windows 的 `file:///C:/...` 前导斜杠。
  3. 若导入名为 `unit_0.txt` 的文件，拷贝源文件到 `books/<id>/unit_0.txt` 会直接**覆盖掉切分好的第 0 个单元文件**；且去重判定仅靠“书名 + 单元数”，容易误伤不同来源的同名笔记文件（如多份 `notes.md`）。

---

### P2 — 低优先级（安全加固 / 契约边界 / 代码卫生）

1. **安全与持久化加固**
   - `tauri.conf.json` 当前 `security.csp` 为 `null`，且桌面端 `identifier` 仍为占位符 `com.example.aiteacher`（影响应用数据目录名及未来签名/上架）。
   - `ConfigStore::save`（[config.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/config.rs#L35-L43)）直接 `fs::write` 非原子写入，且 `config.json` / `webdav.json` 含明文 API Key 与应用密码却使用默认文件权限（Unix 建议原子临时文件 + `rename` 并设 `0600` 权限）。
   - `sync_restore` 未校验远端 `key` 是否含 `/` 或 `..` 路径片段。
   - `scheduler.rs`（[scheduler.rs](file:///Users/zj/Coding/ai-teacher/src-tauri/src/scheduler.rs#L21)）对 `interval` 无上限保护，连续复习很多次后 `Duration::days(interval)` 可能溢出 panic；`reps < 0` 异常脏数据也会触发下标越界。
   - SQLite 未开启 `PRAGMA journal_mode = WAL;` 和 `busy_timeout`，且 `list_questions` / `count_questions` / `latest_attempts` 各自加锁两次存在 TOCTOU；`submit_answer_impl` 与 `submit_review_impl` 多次写表未包入事务。
2. **前后端契约与 UI 边界**
   - [api.ts](file:///Users/zj/Coding/ai-teacher/src/api.ts#L285-L290)：`streamArg` 在未传 `onDelta` 时返回 `{}`，但 Rust 端 `on_progress: Channel<String>` 为必填参数，省略回调会直接报错。
   - [api.ts](file:///Users/zj/Coding/ai-teacher/src/api.ts#L249)：`WRITE_COMMANDS` 包含 `save_settings`，但该命令只写不入包的 `config.json`，会无效触发自动同步防抖计时器。
   - [utils.ts](file:///Users/zj/Coding/ai-teacher/src/utils.ts#L41)：`Home` 键在光标位于 `0` 且首字符为 `\n` 时，`lastIndexOf("\n", -1)` 被 JS 钳位为 `0`，导致光标反常向前跳到索引 `1`。
   - [App.vue](file:///Users/zj/Coding/ai-teacher/src/App.vue#L98-L102)：Vue Router 4 要求 `<transition>` 写在 `<router-view v-slot="{ Component }">` 内部而非外部包裹。
   - [BookDetailView.vue](file:///Users/zj/Coding/ai-teacher/src/views/BookDetailView.vue#L169) 存在错别字「每个小节目的字数」（应为「目标字数」）；且与 [SettingsView.vue](file:///Users/zj/Coding/ai-teacher/src/views/SettingsView.vue#L510) 一样使用了原生 `window.confirm`，与全站 Naive UI 模态风格不一致且在移动端表现不佳。
   - [WrongBookView.vue](file:///Users/zj/Coding/ai-teacher/src/views/WrongBookView.vue#L289-L292)：重练答对后立刻关闭弹窗，用户来不及看简答题的 AI 点评与参考答案；且缺少 `notifyThinking()`。
   - [style.css](file:///Users/zj/Coding/ai-teacher/src/style.css#L396) & [L579](file:///Users/zj/Coding/ai-teacher/src/style.css#L579)：`::-webkit-scrollbar-thumb` 和 `--color-focus-ring` 硬编码暗灰透明度，在夜黑/深灰主题下几乎不可见；[theme.ts](file:///Users/zj/Coding/ai-teacher/src/theme.ts#L114-L115) 仍残留旧版紫色聚焦框色值。
3. **代码重复、冗余与仓库卫生**
   - **大文件与模板重复**：[ReadingView.vue](file:///Users/zj/Coding/ai-teacher/src/views/ReadingView.vue) 高达 1,865 行，其中桌面右栏与手机抽屉的 AI 领读/答疑卡片完整复制粘贴了两份（~160 行）。
   - **版本号不同步**：`package.json` 和 `tauri.conf.json` 为 `0.2.0-rc.2`，但 `src-tauri/Cargo.toml` 仍是 `0.1.0`，导致 WebDAV 备份清单 `manifest.app_version` 始终写出错误的 `0.1.0`。
   - **空目录与死代码**：
     - 遗留空嵌套目录 `src-tauri/src-tauri/src/db`
     - `db.rs` 中 `get_book_source_path` 与 `book_source_path` 完全重复；`get_learning_goal` 重复查了两次 `goal_completions`；`list_learning_goals` 存在 N+1 查询与冗余赋值 `g.started_at = row.get(5)?`
     - 未使用符号：`models::ResplitResult`、旧单元级命令 `start_reading` / `ask` / `ask_selection`（前端已全切章级，仅保留供测试）、`App.vue` 未用导入 `NButton`、`SettingsView.vue` 未用类型 `SyncResult`、`tests/webdav_real_data.rs` 未用 `PathBuf`（且硬编码 `assert_eq!(before.books, 4)`）
     - `cargo clippy` 18 条告警，含 `llm.rs:1943` 对含中文 `&str` 做字节中点切片的潜在 panic。
   - **CI 与测试缺口**：缺少 PR/push 自动验证流水线；`release.yml` 发版前未运行 `cargo test`；前端缺少单元测试覆盖核心纯逻辑（搜索定位、Markdown 渲染、主题切换等）。

---

## 二、标准方案改进建议（架构与工程惯例）

对照行业标准实践，建议在后续迭代中采纳以下更稳妥、易维护的方案（涉及数据库结构变更的部分须按 `AGENTS.md` 规范另行确认后再实施）：

| 领域 | 当前做法 | 更标准的做法 | 收益与成本 |
| --- | --- | --- | --- |
| **WebDAV XML 解析** | 手写 `split("<d:response")` + 字符扫描 | 使用已引入的 `quick-xml` 按 `local_name` 解析 | 零新增依赖，彻底兼容所有标准 WebDAV 服务端 |
| **前端 Markdown 渲染** | `ReadingView.vue` 内 120 行手写正则 | 抽离独立模块，或引入成熟库（如 `markdown-it` + 严格禁用 raw HTML / `DOMPurify`） | 解决代码块、嵌套列表、数学/表格、行内代码误匹配等长尾 bug |
| **确认对话框** | 混用 `window.confirm` 与 `<n-modal>` | 全站统一使用 Naive UI `useDialog()` 或 `<n-modal>` | 跨桌面/iOS 视觉一致，不阻塞 JS 线程 |
| **Tauri 耗时命令** | 同步 `#[tauri::command]` 直接做文件解析与 IO | 改为 `async` 命令 + `tokio::task::spawn_blocking` | 彻底消除大书导入、打开详情、书内搜索时的界面卡顿 |
| **HTTP 客户端** | 每次请求重建 `reqwest::Client` | 进程级共享 `OnceLock<reqwest::Client>`，流式区分连接超时与读超时 | 复用 TLS/连接池，降低延迟，避免长流被总超时掐断 |
| **大包备份/解包** | 整包进 `Vec<u8>` + 拷贝 | 基于磁盘临时文件流式读写 `ZipWriter<File>` / `ZipArchive<File>` + `reqwest::Body::wrap_stream` | 内存占用恒定在 MB 级，杜绝 iOS 大书库 OOM |
| **前端测试与 CI** | 无前端单测、仅发版 tag 触发 CI | 引入 Vitest 覆盖纯逻辑模块 + 增加 PR CI（`pnpm build` + `vitest` + `cargo test` + `cargo clippy`） | 把回归拦在合并前 |

---

## 三、后续完善计划（分阶段路线）

结合 [ROADMAP.md](file:///Users/zj/Coding/ai-teacher/ROADMAP.md) 的三期目标与本次代码审查结果，建议按以下四个阶段推进：

### 阶段 A：稳定性与体验止血（优先处理，聚焦 P0）
1. **跨端与主题修复**：修复暗色系统切「纸白」失效（`theme-mode.ts` / `style.css`）；为手机端阅读页补回顶部返回按钮；补全 `main.ts` 拖拽安全选择器并捕获 `startDragging()` 异常。
2. **数据安全与核心流程修复**：
   - 修复 `regenerate_quiz_impl` 先退旧题再调 LLM 的顺序问题（生成成功后再事务切换）。
   - 修复 `db/split.rs` 多拆分撤销乱序、回滚快照错取原文、长章「续」重切归属分裂三连 bug。
   - 统一 `resolve_data_path` 兼容 Windows/POSIX 路径分隔符。
3. **阅读页竞态与交互修复**：为 `ReadingView` 增加章节加载/流式输出代数隔离；修复 `mark.native-search` 样式与按偏移定位；统一翻章冷却时间戳；修通划词「追问」多轮对话上下文。
4. **WebDAV 同步可用性修复**：用 `quick-xml` 重写 `parse_prop_list`；补齐 `test_connection` 的 `DELETE` 清理与按真实时间排序；打通导入/删书触发 `books/` 自动同步（或明确告知与分层机制保持一致），并修复 `dirty` 竞态与恢复后前端状态刷新。

### 阶段 B：性能打磨、解析质量与代码重构（近期）
1. **消除卡顿与重解析开销**：
   - 将 `import_book` / `get_book_detail` / `get_chapter_content` / `search_book` / `list_books` 等 IO 密集型命令改为 `async` + `spawn_blocking`。
   - 缓存书籍章节目录分组与单元字数（评估是否采用内存缓存，或在用户确认后将章节归属落库），避免每次打开书详情/翻章都重解析整本 PDF/EPUB。
   - 章领读后置的知识点提取与摘要生成改为有限并发或后台异步完成，流式讲解结束后立即释放界面等待。
   - WebDAV 备份/解包改走临时文件流式读写，降低大库内存占用。
2. **LLM 与解析质量提升**：
   - 共享 `reqwest::Client`，流式改为连接超时 + 空闲读超时；缓存不支持 `reasoning_effort` 的模型；修复 SSE 尾行丢失与 `reading_depth` 默认回退。
   - 修复 `parse_markdown` 代码块内 `# ` 误切章、EPUB 子目录 TOC 路径与 `<pre>` 排版保留、`import_book` 源文件名冲突与 `percent_decode` 误伤、`grade_mcq` 首字母误判及 `normalize_quiz` 选项校验。
   - 修复学习目标重设不刷新起始日、今日页复习弹窗 IME 与半提交问题、错题重练答对看不到点评。
3. **工程化与代码重构**：
   - 拆分 `ReadingView.vue`（抽离 `AiAssistantPanel.vue` 消除 160 行重复模板、抽离独立 `markdown.ts`）。
   - 同步 `Cargo.toml` 版本号；删除空目录 `src-tauri/src-tauri/` 与冗余代码；清零 `cargo clippy` 告警；补齐 PR CI 与前端 Vitest 单元测试；开启 SQLite WAL 模式并补齐写操作事务。

### 阶段 C：学习深度增强（对齐 ROADMAP 迭代 2）
1. **划词闭环升级**：在已有划词快问 + 多轮追问基础上，支持将满意的解释一键沉淀为知识点并加入 SM-2 复习队列。
2. **出题与复习智能化**：
   - 难度分层出题（记忆 / 理解 / 应用）与弱项知识点加权。
   - 复习阶段错题改编（换情境/换问法，新题比例可配）。
   - SM-2 复习负担保护（每日到期量阈值、优先排错题与近期失败项；给间隔设合理上限防溢出）。
   - 完善做题中途离开后的进度恢复（断点续做），并将有效阅读纳入 `learning_log` 连续学习统计。
3. **论文阅读模式**：PDF 双栏版式感知提取（按栏序重排）+ 摘要/贡献/方法/局限结构化领读模板。
4. **笔记与批注系统**：明确产品形态（原文高亮 + 旁注/摘录），并与知识点、书内搜索及复习队列打通。

### 阶段 D：数据生态与发布成熟度（对齐 ROADMAP 迭代 3）
1. **学习数据可视化与开放导出**：
   - 学习统计图表（近 30 天学习量、复习量、掌握度曲线）。
   - 导出 Anki（`.apkg` / CSV）与全书概念图谱（知识点关联可视化与点击跳转）。
2. **正式版发布基础设施**：
   - 设计正式发布期的数据库版本化迁移方案（替代当前开发期删库重建机制，变更前须按规范确认）。
   - 接入 `tauri-plugin-updater` 实现自动更新。
   - 迁移正式 Bundle Identifier（替换 `com.example.aiteacher`）、完善 CSP 策略、配置文件权限收紧与桌面/iOS 签名分发流程。
3. **远期评估**：端到端加密真双向云同步（需全库 UUID 主键、`updated_at`、删除墓碑及幂等日志，按 ROADMAP 评估成本后立项）。
