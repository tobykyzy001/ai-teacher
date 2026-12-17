# AI 伴读 —— 问题修复任务清单（模型开发交接文档）

> **用途**：本文档整理了全仓代码审查发现的所有可复现缺陷与工程问题，按优先级与模块拆分为 6 个独立开发批次（共 28 项任务 `FIX-01` ~ `FIX-28`），可直接交给开发模型逐批实施。
> **配合阅读**：动手前请先通读仓库根目录的 `AGENTS.md` 与 `ROADMAP.md`。
>
> **执行状态（2026-11-28）**：`FIX-01` ~ `FIX-28` 已按任务实施并通过回归验收；数据库 SCHEMA 未修改。新增 `docs/fix-report.md` 记录修复结果、测试与仍需实机复核的交互项。本文保留作原始任务追踪。

---

## 0. 开发硬约束（执行前必读）

1. **禁止擅改数据库结构（SCHEMA）**：
   - 本文档内全部 28 项任务均设计为**零 Schema 变更即可完成**。
   - 未获用户明确同意，严禁修改 `src-tauri/src/db.rs` 中的 `SCHEMA`、增删改表/列/约束/索引，严禁引入启动时 `ALTER TABLE` 迁移。
2. **严守前后端契约与安全红线**：
   - `src/api.ts` 是唯一前端契约源，与 `src-tauri/src/models.rs` / `commands.rs` 一一对应；Rust `#[tauri::command]` **不要**加 `rename_all = "snake_case"`。
   - `QuizQuestion` 与 `WrongQuestion` **绝不能**包含 `answer` 或 `explanation` 字段（判分只能在后端完成）。
   - `config.json` 与 `webdav.json` 里的密钥/密码**绝不能**进入备份包或代码/测试常量（保持 `webdav_settings_never_include_secrets_in_backup` 单测通过）。
3. **遵循项目既有前端规范**：
   - 输入框提交按钮统一绑定 `@mousedown="commitComposingInput"`（`src/utils.ts`）+ 点击时空值提示，**不要**用 `:disabled="!x.trim()"` 锁空值（防中文 IME 组词吞点击）。
   - 颜色/字号/间距/圆角/材质统一走 `src/style.css` 的 CSS 令牌与 `.glass-*` / `.mat-press`，**禁止**在视图里硬编码色值或在 `<style scoped>` 中覆盖全局 `.mat-press` 材质属性。
4. **验证与测试红线（每批完成必跑）**：
   - 前端：`pnpm build`（包含 `vue-tsc --noEmit` 严格类型检查）必须全绿。
   - 后端：`cd src-tauri && cargo test` 与 `cargo clippy --all-targets` 必须全绿且零新增告警。
   - 每个后端 bug 修复都必须补充回归单元测试（调用 `*_impl` + `Db::open_in_memory()` + `AI_TEACHER_MOCK_LLM=1`，不依赖 Tauri 运行时与外网）。
5. **明确不在本次修复范围内（勿擅自改动）**：
   - `src-tauri/tauri.conf.json` 中的 `identifier`（`com.example.aiteacher`）——直接改名会导致桌面端老用户 `$APPDATA` 数据目录切换、看似“数据丢失”，需单独设计迁移方案。
   - `ROADMAP.md` 迭代 2 / 3 的新功能开发（划词入复习队列、难度分层、错题改编、论文双栏、笔记系统、统计图表、Anki 导出、概念图谱、自动更新、双向云同步）。

---

## Batch 1：P0 后端数据一致性与核心流程

### FIX-01：重新出题先退役旧题再调 LLM，失败会永久丢失原题库与进度
- **优先级**：P0
- **位置**：`src-tauri/src/commands.rs:497-563`（`regenerate_quiz_impl`、`generate_and_store_questions`）
- **问题现象**：点击「换一批新题」后，若 LLM 超时、限流或返回非法 JSON，原题库已被退役、单元已从 `done`/`skipped` 回退为 `reading` 且 `mastery` 被清空，用户进度与旧批次不可逆丢失。
- **根因**：`regenerate_quiz_impl` 在调用 `generate_and_store_questions`（发起网络请求）之前，先执行了 `db.retire_questions` 和 `db.update_unit_progress`。
- **修复方案**：
  1. 拆出纯出题函数（读净化正文 + 查知识点 + 调 `llm::make_quiz` + `normalize_quiz` 重试一次），先拿到校验通过的 `Vec<QuizDraft>`。
  2. 确认新题有效后，在 `Db` 新增事务方法（单个 SQLite transaction 内）：退役旧批次（写入 `quiz_batches`）→ 插入全部新题 → 若原状态为 `done`/`skipped` 则更新为 `reading` 并清空 `mastery`。
- **验收与测试**：新增单测验证当 LLM 返回错误/非法 JSON 时，旧批次题目、单元 `status` 和 `mastery` 均保持原样；成功时行为与既有单测 `regenerate_quiz_retires_batch_and_keeps_history` 一致。

### FIX-02：多次拆分小节后执行撤销会破坏全书顺序；失败回滚会写坏首子小节文件
- **优先级**：P0
- **位置**：`src-tauri/src/db/split.rs:355-360`、`401-420`（`undo_resplit`）
- **问题现象**：
  1. 若先拆分第 2 节 `u1`（记录 `original_idx = 1`），再拆分第 1 节 `u0`（使 `u1` 当前 `idx` 顺延为 3），之后撤销 `u1` 会把 `u1` 错误插回 `u0` 的子小节中间，打乱全书顺序。
  2. `undo_resplit` 记录文件回滚快照时，对 `unit_id` 查了 `unit_revisions.content`（未拆分前的整段原文）而非磁盘上首子小节的当前分段内容；一旦事务提交失败触发 `restore_files`，会把整段原文覆写到首子小节文件，导致数据重复损坏。
- **根因**：
  1. 撤销重排时将当前活跃列表的 `row.idx` 与过期的 `unit_revisions.original_idx` 比较；实际上首子小节 `unit_id` 始终留在其正确槽位，删除其余子项后原序天然正确。
  2. 第 355–360 行优先取了 `r.content`（归档的旧全文）作为回滚快照。
- **修复方案**：
  1. 第 355–360 行：记录 `snapshots` 时，统一直接从磁盘 `read_at(c, &content_path)` 读取当前真实内容，不使用 `unit_revisions.content`。
  2. 第 401–420 行：删除 `ids[1..]` 后，直接取 `active(c, book_id)` 的当前顺序 `order = rows.iter().map(|r| r.id).collect()` 并 `reindex(c, book_id, &order)`，不再用 `original_idx` 重新插入。
- **验收与测试**：新增单测覆盖“先拆 `u1` → 再拆 `u0` → 撤销 `u1`”，断言 `u0` 的全部子小节连续排在前面、`u1` 紧随其后且全书顺序不乱；补充撤销失败回滚时首子小节磁盘文件不被覆写为整段原文的测试。

### FIX-03：超长章（「续」）内重切分导致子小节归属分裂与 Debug 撤销 Panic
- **优先级**：P0
- **位置**：`src-tauri/src/commands.rs:1104-1124`（`resplit_unit_impl`）、`src-tauri/src/db/split.rs:275-283` & `395-400`
- **问题现象**：超过 3 万字的长章会被 `group_units_into_chapters` 自动拆段并命名 `章名（续）`。对该段内的小节执行拆分时，`save_chapter_snapshot` 写入的是基础大节名 `章名`，而 `db.resplit_unit` 传入的是 `scope.chapter_title`（`章名（续）`）。由于首子小节 `ON CONFLICT DO NOTHING` 保留 `章名`、其余子小节插入 `章名（续）`，同一小节被拆成两章；且 Debug 模式下撤销会直接触发第 400 行 `debug_assert_eq!(retained_chapter, chapter)` Panic。此外若拆分失败，提前提交的全书 `unit_chapter_overrides` 快照也不会回滚。
- **根因**：混用了“大节归属标题（`book_unit_group_titles`）”与“超长拆段展示标题（`group_units_into_chapters` 产出的 `（续）`）”，且快照保存与拆分不在同一事务中。
- **修复方案**：
  1. `resplit_unit_impl` 传入 `db.resplit_unit` 的 `chapter_title` 必须取该单元对应的**原始大节归属标题**（来自 `unit_chapter_overrides` 或 `book_unit_group_titles`），而非 `scope.chapter_title`。
  2. 将“首次保存全书 `unit_chapter_overrides` 快照”作为可选参数合入 `db.resplit_unit` 的同一个数据库事务，确保拆分失败时快照一并回滚。
- **验收与测试**：新增超 3 万字长章（产生 `（续）` 拆段）中重切分并撤销的端到端测试，验证拆分后全部子小节归属同一大节且撤销不 Panic；验证拆分失败（如已锁小节）后 `has_chapter_overrides` 仍为 `false`。

### FIX-04：跨平台路径重定位仅认正斜杠 `books/`，Windows 与 macOS/iOS 互恢复失败
- **优先级**：P0
- **位置**：`src-tauri/src/commands.rs:23-34`、`src-tauri/src/db/split.rs:73-85`、`src-tauri/src/study.rs:120-132`
- **问题现象**：Windows 端保存的 `content_path` / `source_path` 含反斜杠（如 `C:\...\books\1\unit_0.txt`）。经 WebDAV 恢复到 macOS/iOS 后，`stored.find("books/")` 返回 `None`，全部单元正文与封面无法读取。且相同逻辑在三处重复实现。
- **修复方案**：
  1. 在公共模块（如 `db.rs` 或 `ingest.rs`）提供单一公共函数 `resolve_book_path(data_dir: Option<&Path>, stored: &str) -> PathBuf`：
     - 先判断 `Path::new(stored).exists()`，存在则直接返回。
     - 将 `stored` 中的 `\` 归一化为 `/`，查找 `books/` 相对段；若匹配且 `data_dir` 存在，则按 `/` 分段 `fold` 拼到 `data_dir` 上（保证跨平台分隔符正确）。
  2. `commands.rs`、`db/split.rs`、`study.rs` 三处统一调用该函数。
- **验收与测试**：新增单测传入 `C:\Users\u\AppData\Roaming\app\books\3\unit_0.txt` 与 `/var/mobile/.../books/3/unit_0.txt`，在临时目录验证均可正确定位到本地 `books/3/unit_0.txt`。

---

## Batch 2：P0/P1 WebDAV 跨厂商兼容与自动同步闭环

### FIX-05：WebDAV `parse_prop_list` 硬编码 `<d:response`，非坚果云服务端返回空列表
- **优先级**：P0
- **位置**：`src-tauri/src/sync.rs:254-300`
- **问题现象**：Nextcloud、ownCloud、群晖、Apache `mod_dav`、InfiniCLOUD 等标准 WebDAV 服务端返回 `<D:response>`、`<response>` 或 `<dav:response>` 时，`xml.split("<d:response")` 匹配不到任何条目，远端备份列表始终为空。
- **修复方案**：改用仓库已引入的 `quick_xml::Reader` 解析 `PROPFIND` 响应：
  - 按 `local_name`（去除 `prefix:` 后忽略大小写或标准匹配）识别 `response`、`href`、`getcontentlength`、`getlastmodified`、`collection`。
  - 对 `href` 做百分号解码（复用或抽离 `percent_decode`）后取末段文件名，跳过目录（`resourcetype` 含 `collection` 或 `href` 以 `/` 结尾）及非 `.zip` 文件。
- **验收与测试**：在 `sync.rs` 补充 4 组单测 XML：`<d:response>`（坚果云）、`<D:response>`（Apache/群晖）、`<response xmlns="DAV:">`（默认命名空间）、`<ns0:response>`（任意前缀），均能正确解析出 `.zip` 文件名、大小与修改时间。

### FIX-06：自动同步未按承诺在导入/删书/重切分时同步 `books/`
- **优先级**：P0
- **位置**：`src-tauri/src/db.rs:23-28`、`src-tauri/src/commands.rs:1400-1420`、`src/views/SettingsView.vue:188-190`、`src/auto-sync.ts`
- **问题现象**：设置页明确说明“导入或删除书时另传整包（含书籍正文与插图）”，但 `sync_auto_flush` 始终只调 `upload_db_only`，导致另一台设备恢复进度包后出现“书架有书但无正文文件”。
- **修复方案**：
  1. 在 `Db` 或 `AppState` 中新增 `books_dirty: AtomicBool`（与 `dirty` 并列）。在 `import_book`、`remove_book`、`resplit_unit`、`undo_resplit` 成功后置位 `books_dirty = true`（注意 `resplit_unit`/`undo_resplit` 会改写 `books/<id>/unit_*.txt`）。
  2. `sync_auto_flush` 检测到 `books_dirty` 为真时，调用 `upload_full`（同时更新 `LATEST_BOOKS` 与 `LATEST_DB`，或由 `upload_full` 覆盖 `LATEST_BOOKS` 并同步传一份最新 `LATEST_DB` 以免用户只恢复 `LATEST_DB` 拿到旧进度）；失败时保留 `books_dirty` 供重试。
  3. 确保 UI 文案与实际行为 100% 一致。
- **验收与测试**：补充单测验证普通写入仅置 `dirty`、导入/删书/重切分同时置 `books_dirty`，以及上传失败后标记保留。

### FIX-07：自动同步脏标记并发覆写竞态与退出补传不可靠
- **优先级**：P1
- **位置**：`src-tauri/src/db.rs:27, 302-315`、`src-tauri/src/sync.rs:568`、`src-tauri/src/commands.rs:1400-1420`、`src/auto-sync.ts:38-86`
- **问题现象**：
  1. `sync_auto_flush` 先 `take_dirty()` 后执行慢网络上传，上传过程中若用户有新写入将 `dirty` 重新置 `true`，旧上传结束时 `sync::upload` 第 568 行执行 `db.clear_dirty()` 会把这次新写入的脏标记误清，导致新进度永不同步。
  2. 手动 `sync_upload` 与自动 `sync_auto_flush` 缺乏并发互斥，可能同时向远端 PUT。
  3. `auto-sync.ts` 在 `beforeunload` 里发异步 `invoke` 容易被窗口关闭直接掐断；且 `getAutoSyncStatus()` 返回非响应式变量。
- **修复方案**：
  1. 将 `Db.dirty` 改为单调版本号 `write_seq: AtomicU64` + `synced_seq: AtomicU64`：每次写操作 `write_seq.fetch_add(1)`；上传前读取 `target = db.write_seq()`，上传成功后仅更新 `synced_seq` 至 `target`（若期间发生新写操作，`write_seq > target`，不会误清）。
  2. 在 `AppState` 增加 `sync_lock: tokio::sync::Mutex<()>` 串行化上传/恢复操作。
  3. 前端 `auto-sync.ts` 保留 `visibilitychange` 补传，并在桌面端接入 Tauri 窗口 `onCloseRequested`（带 3~5 秒超时保护）完成最后一次 flush 再关闭窗口；将 `lastResult` / `lastError` 改为 Vue `ref`。
- **验收与测试**：新增单测模拟“记录 `seq` → 期间发生新写入 → 旧上传完成”，断言 `is_dirty()` 仍为 `true`。

### FIX-08：WebDAV `test_connection` 未清理探测文件、排序错误、恢复先改盘后验库
- **优先级**：P1
- **位置**：`src-tauri/src/sync.rs:230-245`、`603-605`、`623-689`、`693-708`
- **问题现象**：
  1. `test_connection` 第 705 行误调 `store.get(probe)` 而非 `DELETE`，导致 `.ai-teacher-probe` 残留在远端目录。
  2. `list_remote` 第 604 行对 RFC 2822 时间字符串做字典序排序，实际按英文星期名称排序。
  3. `restore_from_bytes` 先执行 `merge_books` 覆写本地 `unit_*.txt`，之后才由 `db.restore_from_file` 校验数据库 SCHEMA，导致不兼容备份拒绝前已破坏本地文件；且 `merge_books` 不会清理已删除书目、同 ID 换书时会混留旧封面/旧源文件。
  4. `ensure_dir` 仅对末级目录发一次 `MKCOL`，用户配置多级 `folder`（如 `backups/ai-teacher`）时会 409 失败。
- **修复方案**：
  1. `RemoteStore` 新增 `delete(&self, key: &str)`（HTTP `DELETE`），在 `test_connection` 末尾调用清理探测文件。
  2. `list_remote` 排序优先解析 `manifest.created_at`（RFC 3339）或 `chrono::DateTime::parse_from_rfc2822(&s.modified)` 得到时间戳再倒序排列。
  3. `restore_from_bytes` 改为先校验并热覆盖数据库（或先对 `db_path` 跑 `validate_current_schema` 通过后再动文件）；当 `manifest.includes_books == true` 时，将原 `books/` 暂移为 `books.before-restore` 后整体替换新 `books/`（失败时回滚，成功后清理暂存目录）。
  4. `ensure_dir` 对 `folder` 按 `/` 逐级 `MKCOL`。
  5. `sync_restore` 对参数 `key` 做校验：拒绝空字符串、包含 `/`、`\`、`..` 的非法 key，防路径穿越。
- **验收与测试**：新增单测验证不兼容 DB 备份恢复失败后本地 `books/` 原封不动；验证 RFC 2822 跨星期时间戳排序正确；验证非法 `key` 被拒绝。

### FIX-09：备份恢复与删书后未同步清理前端缓存与「继续阅读」路由
- **优先级**：P1
- **位置**：`src/views/SettingsView.vue:443-456`、`512-524`、`src/views/LibraryView.vue:188-202`、`src/App.vue:252-283`
- **问题现象**：
  1. `syncRestore` 成功后未刷新 `useLibraryStore`（切到错题本仍显示旧书单），也未清除 `localStorage["ai-teacher:last-reading"]`。
  2. 书架删除书后未清理指向该书的 `last-reading`，点「继续阅读」进入报错页。
  3. 设置页「测试连接」（LLM 与 WebDAV）在测试前直接覆写本地配置文件，测试失败也会破坏用户原本可用的配置。
- **修复方案**：
  1. `syncRestore` 成功后立即调用 `await library.load(true)` 并清理 `ai-teacher:last-reading`（建议将 `last-reading` 抽成一个小 store 或响应状态，让 `App.vue` 实时隐藏按钮）。
  2. `LibraryView` 删除书籍后同步清理失效的 `last-reading`（或记录 `{ bookId, path }` 以便精确按 `bookId` 清理）。
  3. `test_llm_connection` 改为接受前端传入的临时 `settings`（同 `test_sync_connection`），测试连接不再提前覆写磁盘配置；仅在用户点「保存」或测试通过后由用户保存。

---

## Batch 3：P0 前端跨端交互、主题与阅读页竞态

### FIX-10：系统暗色模式下无法手动切换到「纸白（light）」主题
- **优先级**：P0
- **位置**：`src/theme-mode.ts:81-85`、`src/style.css:305-307`
- **问题现象**：macOS/iOS 处于系统深色模式时，用户点击「纸白」主题，`applyThemeToDom("light")` 移除了 `<html data-theme>`，反而命中 `style.css` 的 `@media (prefers-color-scheme: dark) { :root:not([data-theme]), :root[data-theme="system"] }`，导致 CSS 变量维持暗色而 Naive UI 切回亮色，画面严重错乱。
- **修复方案**：
  - 将 `style.css` 第 306–307 行改为仅匹配 `:root[data-theme="system"]`（移除 `:root:not([data-theme])`）；同时在 `applyThemeToDom` 中始终显式设置 `root.setAttribute("data-theme", key)`（`light` 也设置 `data-theme="light"`）。
- **验收标准**：系统处于 Dark Mode 时，在设置页与阅读页 `Aa` 菜单分别切换 `light` / `sepia` / `slate` / `night` / `system`，确认 `light` 与 `sepia` 完全呈浅色且 Naive UI 与自定义样式一致。

### FIX-11：手机端阅读页无返回/导航入口
- **优先级**：P0
- **位置**：`src/views/ReadingView.vue:65-103` & `1511-1547`、`src/App.vue:137`
- **问题现象**：手机端（`≤820px`）无侧栏且阅读页隐藏底部 Tab 栏，同时阅读页没有返回按钮，用户进入阅读页后无法直接返回书架或书籍详情页。
- **修复方案**：
  - 在 `ReadingView.vue` 的手机端顶部 sticky 栏（`@media (max-width: 820px)` 下显示，桌面端隐藏）左侧添加一个圆形玻璃返回按钮（`.back-fab.glass-control.mat-press`，与右侧 `.aa-fab` 对称，点击调用 `router.back()`，无历史记录时回退 `/library`）。
  - 注意不要压住居中章节标题（给 `.read-col .page-header` 左右留出足够对称 padding）。
- **验收标准**：在 402×874（iPhone 16 Pro）与 390×844 视口下，阅读页左上角可见返回钮且按压有反馈，点击可顺畅退回上一页；桌面端不显示该按钮。

### FIX-12：全局拖拽拦截吞掉开关/单选等控件点击，且未捕获 `startDragging()` 异常
- **优先级**：P0
- **位置**：`src/main.ts:17-20` & `81-82`
- **问题现象**：`DRAG_SAFE_SELECTOR` 漏掉了 `.n-switch`、`[role=switch]`、`.n-radio`、`.n-checkbox`、`.n-slider`、`.n-modal`、`.n-drawer`、`.n-popover`、`.n-dropdown-menu`、`label`、`[contenteditable]` 等元素；在桌面端点击设置页的三个开关或弹窗空白区会触发 `e.preventDefault()` 和 `startDragging()`，导致控件无响应或误拖窗。此外 `startDragging()` 未 `.catch()`，在移动端会产生未捕获 Promise 拒绝。
- **修复方案**：
  1. 扩充 `DRAG_SAFE_SELECTOR` 覆盖全部交互组件、ARIA 交互角色与浮层容器（`.n-switch, [role=switch], [role=radio], [role=checkbox], [role=option], [role=menuitem], .n-radio, .n-checkbox, .n-slider, .n-tag, .n-modal, .n-drawer, .n-popover, .n-dropdown-menu, .n-popconfirm, label, [contenteditable]`）。
  2. 将 `void getCurrentWindow().startDragging()` 改为 `void getCurrentWindow().startDragging().catch(() => {})`。
- **验收标准**：桌面端点击设置页全部开关、测验单选框、弹窗蒙层均正常响应不拖窗；窗口顶部空带拖拽与双击缩放仍正常工作。

### FIX-13：阅读页加载与流式输出缺少竞态隔离，翻章导致内容串章与状态卡死
- **优先级**：P0
- **位置**：`src/views/ReadingView.vue:667-714`、`817-865`、`952-971`
- **问题现象**：快速翻章或在 AI 流式领读/答疑中途翻章时，旧请求的 `onDelta` 和返回结果会写入新章节，且 `resetState()` 未复位 `reading` / `asking` / `askStreaming`，导致新章按钮一直处于加载态。
- **修复方案**：
  1. 新增 `let chapterGen = 0`，在 `resetState()` 与 `onBeforeUnmount()` 中自增 `chapterGen += 1`，同时在 `resetState()` 中复位 `reading.value = false`、`asking.value = false`、`askStreaming.value = false`。
  2. `load()`、`startReading()`、`onAsk()`、`askRound()` 开始前捕获 `const gen = chapterGen`，所有 `onDelta` 回调、`await` 之后的状态写入与 `finally` 复位均检查 `if (gen !== chapterGen) return;`。
- **验收标准**：在 Mock 模式下连续快速点击「下一章」、以及在流式输出中途翻章，新章节不出现旧章内容且加载状态正常结束。

---

## Batch 4：P1 阅读页体验、搜索定位、复习与目标逻辑

### FIX-14：搜索高亮样式在 scoped 下不生效，且跳转忽略后端偏移总命中首次出现
- **优先级**：P1
- **位置**：`src/views/ReadingView.vue:621-646` & `1150-1154`、`src/search-jump.ts:16-81`
- **问题现象**：
  1. `ReadingView.vue:1150` 的 `mark.native-search` 位于 `<style scoped>`，动态 `document.createElement("mark")` 无 `data-v-*` 属性，导致样式失效、退回浏览器默认亮黄高亮（暗色主题不可读）。
  2. `findSearchRange` 完全忽略路由传入的 `start` 偏移，单元内多次出现关键词时点击第 N 条搜索结果始终只高亮第 1 次出现；且 `before + query.length` 未按命中子串实际 UTF-16 长度计算。
- **修复方案**：
  1. 将 `mark.native-search` 改为 `:deep(mark.native-search)`。
  2. 在后端 `SearchHit`（或在 `search-jump.ts`）定位同一单元内的第 `k` 次命中（可根据 `start` 在原文中出现次数计算命中序号，或传递在原文中的匹配序号 `occurrence`），使 `findInElement` 跳过前 `k-1` 次命中；使用 `haystack.slice(start, start + needle.length).join("").length` 计算 `setEnd`。
- **验收标准**：同一小节内关键词出现 3 次时，点击第 3 条搜索结果可准确高亮并滚动到第 3 处；5 套主题下高亮色均清晰可读。

### FIX-15：划词弹窗「追问」未携带历史问答上下文
- **优先级**：P1
- **位置**：`src/views/ReadingView.vue:952-971`、`src/api.ts:330-331`、`src-tauri/src/commands.rs:460-480` & `1227-1247`、`src-tauri/src/llm.rs:674-690` & `1057-1079`
- **问题现象**：划词弹窗占位符提示“就这段内容继续追问…”，但每次追问仅发送当前单句 `question`，后端完全看不到 `askRounds` 里的上一轮问答，导致追问“为什么？”或“举个例子”时上下文断裂。
- **修复方案**：
  1. 后端 `ask_chapter_selection` 增加可选参数 `history: Option<Vec<ChatTurn>>`（默认 `None` 兼容旧调用），在构造 messages 时按 `user` / `assistant` 角色拼入此前成功的问答轮次（可设上限如最近 6 轮防超长）。
  2. 前端 `askRound` 传入 `askRounds.value` 中已完成的 `{ question, answer }` 列表。
- **验收与测试**：新增后端单测验证 `ask_selection_messages` 包含历史问答轮次；前端追问可连续引用上轮回答。

### FIX-16：翻章手势冷却时间戳基准混用 + 手机抽屉高度非响应式
- **优先级**：P1
- **位置**：`src/views/ReadingView.vue:535-540`、`776-815`
- **问题现象**：`onWheel` 用 `e.timeStamp`（自页面加载起的毫秒），`onTouchEnd` 用 `Date.now()`（Unix 纪元毫秒），共用同一个 `swipeLockedUntil`；触发一次触屏横滑后触控板横滑永久失效。另 `drawerHeight` 读取非响应式 `window.innerHeight`，横竖屏旋转时不更新。
- **修复方案**：`onWheel` 与 `onTouchEnd` 统一使用 `performance.now()`；新增响应式 `windowHeight = ref(window.innerHeight)` 并在 `onNarrowResize` 中同步更新。

### FIX-17：修复手写 Markdown 渲染边界，拆分 `ReadingView.vue` 重复代码
- **优先级**：P1
- **位置**：`src/views/ReadingView.vue:190-365`、`589-608`、`1008-1146`
- **问题现象**：
  1. `renderInline` 先替换 `**`/`*` 再替换行内 `` `code` ``，导致行内代码如 `` `a * b * c` `` 被破坏。
  2. 有序列表正则 `/^\d+\s*[.、)]\s*(.+)$/` 未要求 `.` 后带空白，把 `"3.14 是圆周率"` 误渲染为 `<ol><li>14 是圆周率</li></ol>`。
  3. 仅支持 `h1..h4`，`#####`/`######` 原样裸露；`contentBlocks` 匹配 `![alt](name)` 时不跳过围栏代码块，且无 `images_dir` 时直接丢弃非 EPUB 的图片行。
  4. `ReadingView.vue` 高达 1,865 行，桌面 `.ai-col` 与手机抽屉内的 AI 领读/答疑卡片完整重复 ~160 行。
- **修复方案**：
  1. 将 Markdown 渲染抽离到 `src/markdown.ts`（建议修复正则：先占位提取行内 `` `...` `` 再处理粗斜体最后还原、有序列表要求 `.` / `)` 后至少 1 个空白、支持 `#{1,6}`、`contentBlocks` 跟踪围栏代码块且非本地插图按文本保留；或经确认后引入轻量 `markdown-it` 禁用 raw HTML）。
  2. 抽离 `src/components/AiAssistantPanel.vue` 供桌面右栏与手机抽屉复用，消除重复模板。
- **验收标准**：补充针对 `markdown.ts` 的边界用例验证（含代码内 `*`、`3.14`、代码块内 `![a](b)`、`#####` 标题、表格、XSS 转义）。

### FIX-18：今日页复习弹窗修复 IME 二次点击与关窗半提交状态不一致
- **优先级**：P1
- **位置**：`src/views/TodayView.vue:169-177`、`294-340`
- **问题现象**：
  1. 「提交答案」按钮写了 `:disabled="!answer.trim()"` 且缺 `@mousedown="commitComposingInput"`，中文输入法组词时要点两次。
  2. 错题复习在点「提交答案」时只调 `submitAnswer`（答错时顺带把 `due_date` 推到明天但不降 `ease`），点「继续」才调 `submitReview`。用户看到判分结果后若直接关窗，会造成答对未推调度、答错未降 `ease` 且未计入今日已复习数的半提交状态。
- **修复方案**：
  1. 移除 `:disabled="!answer.trim()"`，绑定 `@mousedown="commitComposingInput"`，空值时 `message.warning`。
  2. 在 `onGrade` 中拿到 `submitAnswer` 结果后，**立即自动调用** `api.submitReview(item.id, res.correct)` 并刷新今日计划（或由后端提供单一原子命令），点击「继续」仅用于加载下一条复习项或关闭弹窗。
- **验收标准**：在复习弹窗中提交答案后立刻按 ESC/点遮罩关窗，今日已复习计数与 SM-2 调度均已正确更新。

### FIX-19：学习目标重设不更新起始日，当日完成做题后目标配额动态收缩
- **优先级**：P1
- **位置**：`src-tauri/src/db.rs:438-441`、`src-tauri/src/study.rs:176-201`
- **问题现象**：
  1. `set_learning_goal` 的 `ON CONFLICT DO UPDATE` 未更新 `started_date`，几周后重设新目标时剩余天数仍按旧起始日扣减，与 UI“目标从今天起计算”相悖。
  2. 当日完成某节测验变为 `done` 后，`remaining_units` 立即减 1，可能使 `daily_target` 当场掉 1（如原本 `0/2` 做完 1 节突然变成 `1/1`）。
- **修复方案**：
  1. `set_learning_goal` 冲突更新时同步更新 `started_date = excluded.started_date`。
  2. 计算 `daily_target` 时，分子使用“当前未完成单元数 + 今日 `goal_completions` 中已转为 `done`/`skipped` 的单元数”，保证当日目标额度在一天内稳定不回缩。
- **验收与测试**：在 `commands.rs` / `study.rs` 补充重设目标更新 `started_date` 及当日做完题目标不变的单元测试。

### FIX-20：错题本重练体验、原生弹窗替换与表单细节修复
- **优先级**：P1
- **位置**：`src/views/WrongBookView.vue:286-297`、`src/views/BookDetailView.vue:103, 154, 169-170, 438`、`src/views/SettingsView.vue:510`
- **问题现象**：
  1. `WrongBookView` 重练答对后第 291 行立即 `practiceShow.value = false`，用户无法看到简答题的 AI 点评与参考答案；且缺少 `notifyThinking()`。
  2. `BookDetailView` 第 438 行与 `SettingsView` 第 510 行使用原生 `window.confirm`，与全站 Naive UI 模态不统一且移动端体验差。
  3. `BookDetailView` 第 169 行有错别字「每个小节目的字数」；第 103 行对已在 `resplit_unit_ids` 中的首子小节仍显示「拆分」按钮；`n-input-number` 清空时会产出 `null` 导致 `loadPreview`/`saveGoal` 传 `null`。
- **修复方案**：
  1. `WrongBookView` 答对后保留弹窗展示解析/点评，将按钮切换为「关闭」，并在 `finally` 调用 `notifyThinking()`。
  2. 将两处 `window.confirm` 改为 `<n-modal>`（同 `LibraryView.vue` 的删书确认）或 Naive UI `useDialog()`。
  3. 修正错别字为「目标字数」；`!detail?.resplit_unit_ids.includes(unit.id)` 时才显示「拆分」按钮；`goalWeeks` / `targetChars` 校验非空整数后再调用 API。

---

## Batch 5：P1 后端解析、LLM 客户端、判分与性能稳健性

### FIX-21：Markdown 代码块误切章 & EPUB 目录相对路径 / 嵌套文本 / `<pre>` 排版修复
- **优先级**：P1
- **位置**：`src-tauri/src/ingest.rs:113-123`、`533-546`、`926-1173`
- **问题现象**：
  1. `parse_markdown` 未跟踪围栏代码块（```` ``` ```` / `~~~`），代码块内的 `# 注释` 会把代码块劈成两个章节。
  2. `parse_ncx` / `parse_nav` 解析 href 误用 `opf_dir` 而非 `parent_dir(&ncx_path)` / `parent_dir(&nav_path)`，子目录存放目录文件时匹配失败；且仅采集首个 `Event::Text`，含 `&amp;` 或内嵌 `<span>` 时标题被截断。
  3. `xhtml_to_paragraphs` 将 `<pre>` 换行压成空格、丢弃 `<h1..h6>` 级别，且 `skip_depth -= 1` 未防负值下溢。
- **修复方案**：
  1. `parse_markdown` 增加围栏代码块状态跟踪，代码块内忽略 `# ` 切章与空行分段。
  2. `parse_ncx` / `parse_nav` 传入目录文件自身目录，改为在 `</text>` / `</a>` 闭合时提交拼接好的完整文本。
  3. `xhtml_to_paragraphs` 对 `<pre>` 跟踪 `in_pre` 保留原始换行并输出围栏代码块，对 `h1..h6` 保留 Markdown `#` 前缀，`skip_depth = skip_depth.saturating_sub(1)`。
- **验收与测试**：新增 4 组单测覆盖 Markdown 代码块含 `# `、子目录 `OEBPS/xhtml/nav.xhtml`、含 `<span>`/`&amp;` 的目录标题、含 `<pre>` 的 XHTML。

### FIX-22：PDF 全局 Panic Hook 并发竞态与导入路径/同名文件覆写修复
- **优先级**：P1
- **位置**：`src-tauri/src/ingest.rs:198-238`、`1747-1754`、`1794-1824`
- **问题现象**：
  1. `extract_with_pdf_extract` / `extract_with_lopdf` 无锁修改全局 `std::panic::set_hook`，存在并发竞态。
  2. `normalize_import_path` 对非 `file:` 本地路径也做 `percent_decode`（误伤含 `%20` 的真实文件名），且未去除 Windows `file:///C:/...` 的前导 `/`。
  3. 导入文件名为 `unit_0.txt` 的书时，拷贝源文件到 `books/<id>/unit_0.txt` 会直接覆写第 0 个单元文件。
- **修复方案**：
  1. 为 PDF 提取加静态 `Mutex<()>`（或用 thread-local 静音标记包装一次全局 hook）消除 `set_hook` 竞态。
  2. `normalize_import_path` 仅在以 `file:` 开头时执行协议剥离 + `percent_decode`，并在 `/[A-Za-z]:/` 形态下剥去 Windows 前导 `/`。
  3. 拷贝源文件入 `books/<id>/` 时统一落盘为 `source.<ext>`（例如 `source.epub` / `source.pdf` / `source.md` / `source.txt`），彻底避免与 `unit_*.txt`、`cover.*` 撞名。
- **验收与测试**：新增单测覆盖含 `%20` 本地文件名、Windows `file:///C:/...`、以及导入 `unit_0.txt` 时不覆写单元正文。

### FIX-23：单选判分 `grade_mcq` 首字母误判 & `normalize_quiz` 未校验单选答案
- **优先级**：P1
- **位置**：`src-tauri/src/commands.rs:663-744`、`src-tauri/src/llm.rs:872-925`
- **问题现象**：`leading_letter` 只要首字符是英文字母就返回该字母，导致答案为 `A` 时用户输入 `"Anything"` 也会判对；且 `normalize_quiz` 未校验单选题的 `answer` 是否对应 4 个选项之一。
- **修复方案**：
  1. `leading_letter` 仅当字符串长度恰好为 1（如 `"A"`）或第 2 个字符是选项分隔符（`.`、`．`、`、`、`)`、`）`、`:`、`：`、空白）时才视为选项字母，且限制在选项实际字母集合（如 `a..='d'`）内。
  2. `normalize_quiz` 对 `QType::Mcq` 验证 `answer` 可解析为 4 个选项之一（否则返回 `None` 触发重试）。
- **验收与测试**：补充 `grade_mcq("Anything", "A", &options) == false` 与 `normalize_quiz` 拒绝 `answer: "E"` 的单元测试。

### FIX-24：LLM 客户端连接复用、流式读超时、SSE 尾行修复与参数缓存
- **优先级**：P1
- **位置**：`src-tauri/src/llm.rs:236-456`、`578-612`、`1011`
- **问题现象**：
  1. `chat`、`chat_stream_for`（及 `sync.rs` `WebDavStore::new`）每次请求新建 `reqwest::Client`，无连接池复用。
  2. 流式请求使用 `.timeout(120s)` 限制总时长，长章节深入领读容易中途断流。
  3. SSE 结束时若最后一行未以 `\n` 结尾，`pending` 缓冲区残留行会被直接丢弃。
  4. 不支持 `reasoning_effort` 的模型只缓存了一次性提示，后续每次调用仍先白发一次 400 请求。
  5. `READING_DEPTH_PROMPTS[0]` 是 `"concise"` 而非 `"standard"`，未知值回退错位；mock `grade_short` 用字节长度 `.len() >= 10` 而非字符数。
- **修复方案**：
  1. 抽取进程级 `OnceLock<reqwest::Client>`：非流式用 `connect_timeout(15s)` + `timeout(120s)`，流式改用 `connect_timeout(15s)` + `read_timeout(60s)`（单块空闲超时而非整条流总超时）。
  2. SSE 循环结束（`None`）后，若 `pending` 非空则同样按行解析一次。
  3. 新增 `thinking_rejected_cache`（键为 `base_url|model|disable_thinking`），曾因 400/422 降级成功过的模型后续直接跳过 `reasoning_effort`。
  4. `reading_preference_prompt` 显式传入默认键（`"default"` / `"standard"`），不盲取索引 0。
  5. mock `grade_short` 改为 `given.trim().chars().count() >= 10`（同步检查现有单测预期）。
- **验收与测试**：新增单测验证无尾 `\n` 的 SSE 帧不丢数据、`reading_depth` 未知值回退到 `"standard"`、不支持思考参数的模型第二次调用不再发 `reasoning_effort`。

### FIX-25：消除同步命令主线程阻塞、高频重解析源文件与章领读串行长等待
- **优先级**：P1
- **位置**：`src-tauri/src/commands.rs:176-222`、`407-411`、`976-1055`
- **问题现象**：
  1. `import_book`、`list_books`、`get_book_detail`、`get_chapter_content`、`search_book` 等均为同步 `#[tauri::command]`，在 Tauri v2 中阻塞主线程导致大书操作 UI 假死。
  2. `book_unit_group_titles` 与 `measure_book_units` 每次调用都重新从磁盘解析整本 PDF/EPUB 并读取全书所有 `unit_*.txt` 数字符数。
  3. `start_chapter_reading_impl` 在流式讲解结束后对章内所有小节串行调用 2 次 LLM（5 节即 10 次串行等待），前端长时间卡在 loading。
- **修复方案**：
  1. 将 IO / 解析密集型命令改为 `async` 并在内部通过 `tokio::task::spawn_blocking` 执行（保持返回类型与前端 `api.ts` 契约完全不变）。
  2. 在 `AppState` 中增加轻量内存缓存（如 `Mutex<HashMap<i64, CachedBookStructure>>`，缓存每个 `book_id` 的大节标题与单元字数，在 `import_book` / `remove_book` / `resplit_unit` / `undo_resplit` / `sync_restore` 时失效），避免重复解析整本 PDF/EPUB。
  3. `start_chapter_reading_impl` 对章内各小节的 `ensure_unit_registered` 改为有限并发（如 `futures_util::stream::iter(...).buffer_unordered(3)`），显著缩短多节章节的收尾等待时间。
- **验收与测试**：验证缓存失效路径正确（重切分、恢复备份、删书后不会读到旧缓存）；并发登记保持幂等不产生重复复习项。

### FIX-26：WebDAV 备份打包与解包改走临时文件流式读写，降低内存峰值
- **优先级**：P1
- **位置**：`src-tauri/src/sync.rs:335-394`、`497-520`、`610-628`
- **问题现象**：`build_backup` 在内存 `Cursor<Vec<u8>>` 中构建完整 `books.zip`，`unpack_backup` 又 `bytes.to_vec()` 拷贝一份，大书库在 iOS 上极易 OOM。
- **修复方案**：
  1. 增加基于文件路径的内部构建/解包函数，使用 `ZipWriter::new(std::fs::File)` 和 `ZipArchive::new(std::fs::File)` 流式读写磁盘临时文件，保持原有内存接口供轻量单测调用或一并迁移。
  2. `WebDavStore::put` / `get` 支持基于文件流传输（或分块写出到临时文件再解包），避免将几百 MB 压缩包双倍常驻堆内存。
- **验收与测试**：既有 `sync.rs` 全部打包/解包/截断头 manifest 读取测试保持全绿。

---

## Batch 6：P2 安全加固、契约边界、代码卫生与工程链路

### FIX-27：SQLite 事务与 WAL 加固、`scheduler.rs` 溢出防护、`ConfigStore` 原子写盘
- **优先级**：P2
- **位置**：`src-tauri/src/db.rs:289-298, 456-521, 820-894`、`src-tauri/src/commands.rs:601-638, 907-920`、`src-tauri/src/scheduler.rs:14-27`、`src-tauri/src/config.rs:35-43`
- **修复内容**：
  1. `Db::init` 对文件库开启 `PRAGMA journal_mode = WAL;` 与 `PRAGMA busy_timeout = 5000;`（仅文件库，内存库跳过以免改变内存行为）。
  2. `list_questions` / `count_questions` / `latest_attempts` 合并为单锁单条 SQL（子查询读 `quiz_batches`），消除两次加锁间的 TOCTOU；合并 `submit_answer_impl` 与 `submit_review_impl` 的多步写库为单事务。
  3. 清理 `db.rs` 中 `get_learning_goal` 的重复子查询和 `list_learning_goals` 的 N+1 查询与冗余赋值。
  4. `scheduler::next_schedule` 对 `reps` 钳位 `>= 0`，对 `interval` 设合理上限（如 `36500` 天 ≈ 100 年），杜绝极端情况下 `chrono::Duration::days` 溢出 panic。
  5. `ConfigStore::save` 改为写同目录临时文件后 `fs::rename` 原子替换；在 Unix (`#[cfg(unix)]`) 下将配置文件权限设为 `0o600`。
- **验收与测试**：补充 `next_schedule` 极端大 `reps` / 负 `reps` 单测，以及 `ConfigStore::save` 原子写入与权限测试。

### FIX-28：契约细节、样式对比度、仓库卫生、Clippy 告警与 CI 补齐
- **优先级**：P2
- **位置**：见下方逐项清单
- **修复内容**：
  1. **前端契约与边界**：
     - `src/api.ts:285-290`：`streamArg` 即使未传 `onDelta` 也返回空 `Channel<string>()`，避免 Rust 报缺少必填 `onProgress`。
     - `src/api.ts:249`：`WRITE_COMMANDS` 移除 `save_settings`（其只写不入包的 `config.json`）。
     - `src/utils.ts:41`：`Home` 键当 `active === 0` 时直接 `next = 0`，修复首字符为 `\n` 时前跳至索引 1 的 bug。
     - `src/App.vue:98-102`：按 Vue Router 4 规范将 `<transition>` 移入 `<router-view v-slot="{ Component }">` 内部；移除未用导入 `NButton`。
     - `src/views/SettingsView.vue:291`：移除未用类型导入 `SyncResult`。
     - `src/style.css:396, 579` & `src/theme.ts:114-115`：暗色主题下补全 `--color-focus-ring` 与滚动条 thumb 令牌色（替代硬编码暗灰），清理 `theme.ts` 残留紫色聚焦边框。
  2. **版本同步与死代码/空目录清理**：
     - 同步 `src-tauri/Cargo.toml` 版本号与 `package.json` / `tauri.conf.json` 一致（`0.2.0-rc.2`），修复备份清单 `app_version` 错误上报 `0.1.0`。
     - 删除仓库遗留空目录 `src-tauri/src-tauri/`。
     - 删除 `db.rs` 重复方法（保留 `get_book_source_path` 移除 `book_source_path`）；清理未用类型 `models::ResplitResult` 及 `tests/webdav_real_data.rs` 未用 `PathBuf`（且移除硬编码 `assert_eq!(before.books, 4)` 改为 `before.books > 0`）。
  3. **清零全部 `cargo clippy --all-targets` 告警**：
     - 重点修复 `src-tauri/src/llm.rs:1943, 1946`：`response[..mid].as_bytes()` 改为 `&response.as_bytes()[..mid]`（避免含中文字符串字节中点切片 panic），并清理其余 16 条 clippy 建议。
  4. **补齐工程 CI 护栏**：
     - 新增 `.github/workflows/ci.yml`（在 PR / push 到 `main` 时运行 `pnpm build` + `cargo test` + `cargo clippy --all-targets -- -D warnings`）。
     - 在 `.github/workflows/release.yml` 打包前增加 `cargo test` 步骤。
     - （可选加分）接入轻量 Vitest，为 `src/markdown.ts`、`src/search-jump.ts`、`src/theme-mode.ts`、`src/utils.ts` 补齐前端单元测试。

---

## 推荐执行顺序与验收清单

建议按 `Batch 1 → Batch 2 → Batch 3 → Batch 4 → Batch 5 → Batch 6` 顺序推进，每完成一个 Batch 执行一次全量验收再进入下一批：

```bash
# 1. 前端严格类型检查与打包
pnpm build

# 2. 后端全量测试（含 localhost 模拟 HTTP 测试）
cd src-tauri && cargo test

# 3. 后端静态检查（目标零警告）
cd src-tauri && cargo clippy --all-targets
```

完成后请同步检查 `docs/code-audit.md` 与 `ROADMAP.md` 中相关条目状态，并向用户汇报每批改动与测试结果。
