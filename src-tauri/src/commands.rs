use std::path::{Path, PathBuf};

use tauri::State;

use crate::config::{config_path, ConfigStore};
use crate::db::{resolve_book_path, Db, QuestionRow, ReviewRow, UnitRow};
use crate::ingest;
use crate::llm;
use crate::models::*;
use crate::scheduler;

type SharedStructureCache = std::sync::Arc<StructureCache>;

pub struct AppState {
    pub db: Db,
    pub app_data_dir: PathBuf,
    pub sync_lock: tokio::sync::Mutex<()>,
    pub structure_cache: SharedStructureCache,
}

pub fn invalidate_structure_cache(state: &State<'_, AppState>, book_id: Option<i64>) {
    if let Ok(mut cache) = state.structure_cache.lock() {
        if let Some(id) = book_id {
            cache.remove(&id);
        } else {
            cache.clear();
        }
    }
}

fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

/// iOS 每次安装都会换数据容器 UUID：库内绝对路径（content_path/source_path）随之失效。
/// 不存在时以数据库所在目录（当前 app_data_dir）为根，取路径中 books/ 起的相对段重建。
fn resolve_data_path(db: &Db, stored: &str) -> PathBuf {
    let data_dir = db.data_dir().ok().flatten();
    resolve_book_path(data_dir.as_deref(), stored)
}

fn read_unit_content(db: &Db, unit: &UnitRow) -> Result<String, String> {
    let p = resolve_data_path(db, &unit.content_path);
    std::fs::read_to_string(&p).map_err(|e| format!("无法读取单元内容：{e}"))
}

/// 喂给 LLM 做「出题 / 提炼知识点 / 写摘要」的正文：先剥掉书自带的习题区块与答案键
/// （见 `ingest::strip_exercises`）。阅读页展示、领读、答疑仍用完整正文，不动。
///
/// 剥离后若正文被剥空（整单元就是习题，如"面试自测 10 道题"），退回原文——
/// 空输入只会让模型瞎编，不如让它基于原文提炼。
fn read_unit_content_for_llm(db: &Db, unit: &UnitRow) -> Result<String, String> {
    let raw = read_unit_content(db, unit)?;
    let stripped = ingest::strip_exercises(&raw);
    if stripped.trim().chars().count() < 200 {
        return Ok(raw);
    }
    Ok(stripped)
}

fn question_to_public(q: &QuestionRow) -> QuizQuestion {
    QuizQuestion {
        id: q.id,
        unit_id: q.unit_id,
        qtype: crate::models::QType::parse(&q.qtype).unwrap_or(crate::models::QType::Short),
        stem: q.stem.clone(),
        options: q.options.clone(),
        knowledge_point: q.knowledge_point.clone(),
    }
}

fn row_to_unit(row: &UnitRow) -> Unit {
    Unit {
        id: row.id,
        book_id: row.book_id,
        idx: row.idx,
        title: row.title.clone(),
        status: UnitStatus::parse(&row.status).unwrap_or(UnitStatus::Unread),
        mastery: row.mastery,
    }
}

// ---------- 业务实现（可在无 Tauri 运行时的测试中直接调用） ----------

pub fn load_settings(app_data_dir: &Path) -> LlmSettings {
    ConfigStore::<LlmSettings>::new(config_path(app_data_dir)).load()
}

pub fn save_settings_to(app_data_dir: &Path, settings: &LlmSettings) -> Result<(), String> {
    ConfigStore::<LlmSettings>::new(config_path(app_data_dir)).save(settings)
}

/// 前一单元上下文：优先用已存的单元摘要，否则取上一单元正文前 300 字符。
fn prev_context(db: &Db, unit: &UnitRow) -> Option<String> {
    let prev = db.prev_unit(unit.id).ok()??;
    if let Some(summary) = db.get_unit_summary(prev.id).ok().flatten() {
        // 旧版本可能把模型思考存进了摘要，读出来先剥掉，避免污染后续领读上下文
        let summary = llm::strip_thinking(&summary);
        if !summary.trim().is_empty() {
            return Some(format!("《{}》：{}", prev.title, summary));
        }
    }
    let content = read_unit_content(db, &prev).ok()?;
    let excerpt: String = content.chars().take(300).collect();
    Some(format!("《{}》：{}", prev.title, excerpt))
}

pub async fn start_reading_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    on_explain: &mut (dyn FnMut(&str) + Send),
) -> Result<ReadingSession, String> {
    let (unit, _book_title) = db
        .get_unit_with_book_title(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let content = read_unit_content(db, &unit)?;
    let prev_ctx = prev_context(db, &unit);
    let explanation =
        llm::explain_stream(settings, &content, prev_ctx.as_deref(), on_explain).await?;

    ensure_unit_registered(db, settings, &unit, &content).await?;
    // 知识点取已入库的（与复习项一致）；首次学习时即 ensure_unit_registered 提取的
    let knowledge_points = db
        .knowledge_points_of_unit(unit_id)
        .map_err(|e| e.to_string())?;
    Ok(ReadingSession {
        explanation,
        knowledge_points,
    })
}

pub async fn ask_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    question: &str,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    let unit = db
        .get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let content = read_unit_content(db, &unit)?;
    let prev_ctx = prev_context(db, &unit);
    llm::ask_stream(settings, &content, prev_ctx.as_deref(), question, on_delta).await
}

pub async fn ask_selection_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    quote: &str,
    question: &str,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    let unit = db
        .get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let content = read_unit_content(db, &unit)?;
    let prev_ctx = prev_context(db, &unit);
    llm::ask_selection_stream(
        settings,
        &content,
        prev_ctx.as_deref(),
        quote,
        question,
        on_delta,
    )
    .await
}

// ---------- 章节级阅读（章为阅读/领读单位，单元仍是做题/复习单位） ----------

/// 章正文喂给 LLM 的字符上限；超出部分由 cap_llm_input 取头尾拼接。
const MAX_CHAPTER_LLM_CHARS: usize = 15000;

/// 每个单元所属"大节"标题：优先按源文件目录层级重解析（不入库，EPUB 取 NCX/nav 顶层
/// 条目）；源文件缺失、解析失败或单元数对不上时，回退按单元标题推导（去"（N）"后缀）。
fn book_unit_group_titles(db: &Db, book_id: i64, rows: &[UnitRow]) -> Vec<String> {
    // 手动切分后源文件默认切分数量不再对齐，现用本次保存的章归属。
    if db.has_chapter_overrides(book_id).unwrap_or(false) {
        let manual = db.chapter_titles(book_id).unwrap_or_default();
        return rows
            .iter()
            .map(|row| {
                manual
                    .get(&row.id)
                    .cloned()
                    .unwrap_or_else(|| ingest::chapter_group_title(&row.title).to_string())
            })
            .collect();
    }
    let fallback = || -> Vec<String> {
        rows.iter()
            .map(|r| ingest::chapter_group_title(&r.title).to_string())
            .collect()
    };
    let source_path = match db.get_book_source_path(book_id) {
        Ok(Some(p)) => p,
        _ => return fallback(),
    };
    let source = resolve_data_path(db, &source_path);
    if !source.exists() {
        return fallback();
    }
    let parsed = match ingest::parse_file_grouped(&source) {
        Ok(p) => p,
        Err(_) => return fallback(),
    };
    ingest::unit_group_titles(&parsed, rows.len()).unwrap_or_else(fallback)
}

/// 分组输入 (id, idx, 大节标题, 内容字符数)；读不到内容的单元按 0 字计。
fn measure_book_units(db: &Db, book_id: i64, rows: &[UnitRow]) -> Vec<(i64, i64, String, usize)> {
    let titles = book_unit_group_titles(db, book_id, rows);
    rows.iter()
        .zip(titles)
        .map(|(r, group_title)| {
            let n = read_unit_content(db, r)
                .map(|c| c.chars().count())
                .unwrap_or(0);
            (r.id, r.idx, group_title, n)
        })
        .collect()
}

struct ChapterScope {
    book_title: String,
    chapter_title: String,
    chapter_number: usize,
    chapter_count: usize,
    prev_chapter_unit_id: Option<i64>,
    next_chapter_unit_id: Option<i64>,
    units: Vec<(UnitRow, String)>,
    images_dir: Option<String>,
}

/// 定位 unit_id 所在章：全书单元按标题推导分组（超长章自动拆段，见 ingest）。
type StructureCache =
    std::sync::Mutex<std::collections::HashMap<i64, Vec<(i64, i64, String, usize)>>>;

fn cached_measurement(
    db: &Db,
    book_id: i64,
    rows: &[UnitRow],
    cache: Option<&StructureCache>,
) -> Vec<(i64, i64, String, usize)> {
    if let Some(cached) = cache.and_then(|c| c.lock().ok()?.get(&book_id).cloned()) {
        return cached;
    }
    let measured = measure_book_units(db, book_id, rows);
    if let Some(cache) = cache {
        if let Ok(mut cache) = cache.lock() {
            cache.insert(book_id, measured.clone());
        }
    }
    measured
}

fn resolve_chapter(db: &Db, unit_id: i64) -> Result<ChapterScope, String> {
    resolve_chapter_with_cache(db, unit_id, None)
}

fn resolve_chapter_with_cache(
    db: &Db,
    unit_id: i64,
    cache: Option<&StructureCache>,
) -> Result<ChapterScope, String> {
    let (unit, book_title) = db
        .get_unit_with_book_title(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let rows = db.list_unit_rows(unit.book_id).map_err(|e| e.to_string())?;
    let measured = cached_measurement(db, unit.book_id, &rows, cache);
    let groups = ingest::group_units_into_chapters(&measured);
    let pos = groups
        .iter()
        .position(|g| g.unit_ids.contains(&unit_id))
        .ok_or("未找到该单元所属章节")?;
    let group = &groups[pos];
    let mut units = Vec::with_capacity(group.unit_ids.len());
    for uid in &group.unit_ids {
        let row = rows.iter().find(|r| r.id == *uid).ok_or("章节数据异常")?;
        let content = read_unit_content(db, row)?;
        units.push((row.clone(), content));
    }
    // 图片目录：单元文件在 books/<id>/ 下，插图在 images/ 子目录（不存在即无插图）
    let images_dir = units
        .first()
        .and_then(|(row, _)| {
            let p = resolve_data_path(db, &row.content_path);
            p.parent().map(|d| d.to_path_buf())
        })
        .map(|p| p.join("images"))
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().to_string());
    Ok(ChapterScope {
        book_title,
        chapter_title: group.title.clone(),
        chapter_number: pos + 1,
        chapter_count: groups.len(),
        prev_chapter_unit_id: pos
            .checked_sub(1)
            .and_then(|p| groups[p].unit_ids.first().copied()),
        next_chapter_unit_id: groups
            .get(pos + 1)
            .and_then(|g| g.unit_ids.first().copied()),
        units,
        images_dir,
    })
}

fn chapter_plain_text(scope: &ChapterScope) -> String {
    scope
        .units
        .iter()
        .map(|(_, c)| c.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn get_chapter_content_impl_cached(
    db: &Db,
    unit_id: i64,
    cache: &StructureCache,
) -> Result<ChapterContent, String> {
    get_chapter_content_with_cache(db, unit_id, Some(cache))
}

#[cfg(test)]
pub fn get_chapter_content_impl(db: &Db, unit_id: i64) -> Result<ChapterContent, String> {
    get_chapter_content_with_cache(db, unit_id, None)
}

pub fn get_chapter_content_with_cache(
    db: &Db,
    unit_id: i64,
    cache: Option<&StructureCache>,
) -> Result<ChapterContent, String> {
    let scope = resolve_chapter_with_cache(db, unit_id, cache)?;
    let first_unit_id = scope.units[0].0.id;
    let saved_session = db
        .get_chapter_explanation(first_unit_id)
        .ok()
        .flatten()
        .and_then(|(explanation, knowledge_points)| {
            // 旧版本可能把模型思考存进了讲解，展示前先剥掉；剥完为空就当没存过，让用户重新领读
            let explanation = llm::strip_thinking(&explanation);
            if explanation.trim().is_empty() {
                None
            } else {
                Some(ReadingSession {
                    explanation,
                    knowledge_points,
                })
            }
        });
    Ok(ChapterContent {
        book_title: scope.book_title,
        chapter_title: scope.chapter_title,
        chapter_number: scope.chapter_number as i64,
        chapter_count: scope.chapter_count as i64,
        prev_chapter_unit_id: scope.prev_chapter_unit_id,
        next_chapter_unit_id: scope.next_chapter_unit_id,
        segments: scope
            .units
            .iter()
            .map(|(row, content)| ChapterSegment {
                unit: row_to_unit(row),
                content: content.clone(),
            })
            .collect(),
        saved_session,
        images_dir: scope.images_dir,
    })
}

/// 单元首次学习的幂等登记（章领读与单元领读共用）：状态→reading（done/skipped 不动）、
/// 无复习项才提取知识点建复习项（明天到期）、无摘要才生成摘要。
async fn ensure_unit_registered(
    db: &Db,
    settings: &LlmSettings,
    unit: &UnitRow,
    content: &str,
) -> Result<(), String> {
    if unit.status == UnitStatus::Unread.as_str() {
        db.update_unit_progress(unit.id, UnitStatus::Reading.as_str(), unit.mastery)
            .map_err(|e| e.to_string())?;
        db.record_unit_started(unit.id, unit.book_id, &scheduler::due_date(today(), 0))
            .map_err(|e| e.to_string())?;
    }
    // 知识点与摘要都只基于净化后的正文：书自带的思考题与 `> 提示：`（答案键）
    // 曾把"考点"污染成三条要点的拼接句，也让摘要变成对习题的复述
    let llm_content = {
        let stripped = ingest::strip_exercises(content);
        if stripped.trim().chars().count() < 200 {
            content.to_string()
        } else {
            stripped
        }
    };
    if !db.has_review_items(unit.id).map_err(|e| e.to_string())? {
        let knowledge_points = llm::knowledge_points(settings, &llm_content).await?;
        let due = scheduler::due_date(today(), 1);
        for kp in &knowledge_points {
            db.insert_review_item(
                unit.id,
                kp,
                None,
                scheduler::INITIAL_EASE,
                1,
                0,
                &due,
                "study",
            )
            .map_err(|e| e.to_string())?;
        }
    }
    if db
        .get_unit_summary(unit.id)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        match llm::summarize(settings, &llm_content).await {
            Ok(summary) => {
                let updated_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                if let Err(e) = db.upsert_unit_summary(unit.id, &summary, &updated_at) {
                    eprintln!("保存单元摘要失败：{e}");
                }
            }
            Err(e) => eprintln!("生成单元摘要失败（忽略）：{e}"),
        }
    }
    Ok(())
}

pub async fn start_chapter_reading_with_cache(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    cache: Option<&StructureCache>,
    on_explain: &mut (dyn FnMut(&str) + Send),
) -> Result<ReadingSession, String> {
    start_chapter_reading_cached_impl(db, settings, unit_id, cache, on_explain).await
}

#[cfg(test)]
pub async fn start_chapter_reading_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    on_explain: &mut (dyn FnMut(&str) + Send),
) -> Result<ReadingSession, String> {
    start_chapter_reading_cached_impl(db, settings, unit_id, None, on_explain).await
}

async fn start_chapter_reading_cached_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    cache: Option<&StructureCache>,
    on_explain: &mut (dyn FnMut(&str) + Send),
) -> Result<ReadingSession, String> {
    let scope = resolve_chapter_with_cache(db, unit_id, cache)?;
    let chapter_text = ingest::cap_llm_input(&chapter_plain_text(&scope), MAX_CHAPTER_LLM_CHARS);
    let prev_ctx = prev_context(db, &scope.units[0].0);
    let explanation = llm::explain_chapter_stream(
        settings,
        &scope.chapter_title,
        &chapter_text,
        prev_ctx.as_deref(),
        on_explain,
    )
    .await?;

    // 章内每个小节幂等登记；单小节失败不拖垮整章领读
    for group in scope.units.chunks(3) {
        futures_util::future::join_all(group.iter().map(|(unit, content)| async move {
            if let Err(e) = ensure_unit_registered(db, settings, unit, content).await {
                eprintln!("小节「{}」登记失败（忽略）：{e}", unit.title);
            }
        }))
        .await;
    }
    // 展示用知识点 = 各小节已入库知识点的有序去重并集
    let mut all_kps: Vec<String> = Vec::new();
    for (unit, _) in &scope.units {
        match db.knowledge_points_of_unit(unit.id) {
            Ok(kps) => {
                for kp in kps {
                    if !all_kps.contains(&kp) {
                        all_kps.push(kp);
                    }
                }
            }
            Err(e) => eprintln!("读取小节知识点失败：{e}"),
        }
    }
    // 讲解本地持久化：重开页面直接展示，"重新领读"时覆盖
    let updated_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let first_unit_id = scope.units[0].0.id;
    if let Err(e) =
        db.upsert_chapter_explanation(first_unit_id, &explanation, &all_kps, &updated_at)
    {
        eprintln!("保存章节领读讲解失败：{e}");
    }
    Ok(ReadingSession {
        explanation,
        knowledge_points: all_kps,
    })
}

#[cfg(test)]
pub async fn ask_chapter_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    question: &str,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    ask_chapter_cached_impl(db, settings, unit_id, question, None, on_delta).await
}

async fn ask_chapter_cached_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    question: &str,
    cache: Option<&StructureCache>,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    let scope = resolve_chapter_with_cache(db, unit_id, cache)?;
    let chapter_text = ingest::cap_llm_input(&chapter_plain_text(&scope), MAX_CHAPTER_LLM_CHARS);
    let prev_ctx = prev_context(db, &scope.units[0].0);
    llm::ask_stream(
        settings,
        &chapter_text,
        prev_ctx.as_deref(),
        question,
        on_delta,
    )
    .await
}

#[cfg(test)]
pub async fn ask_chapter_selection_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    quote: &str,
    question: &str,
    history: Option<&[llm::ChatTurn]>,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    ask_chapter_selection_cached_impl(
        db, settings, unit_id, quote, question, history, None, on_delta,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn ask_chapter_selection_cached_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
    quote: &str,
    question: &str,
    history: Option<&[llm::ChatTurn]>,
    cache: Option<&StructureCache>,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    let scope = resolve_chapter_with_cache(db, unit_id, cache)?;
    let chapter_text = ingest::cap_llm_input(&chapter_plain_text(&scope), MAX_CHAPTER_LLM_CHARS);
    let prev_ctx = prev_context(db, &scope.units[0].0);
    llm::ask_selection_stream_with_history(
        settings,
        &chapter_text,
        prev_ctx.as_deref(),
        quote,
        history,
        question,
        on_delta,
    )
    .await
}

pub async fn generate_quiz_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
) -> Result<Vec<QuizQuestion>, String> {
    let existing = db.list_questions(unit_id).map_err(|e| e.to_string())?;
    if !existing.is_empty() {
        return Ok(existing.iter().map(question_to_public).collect());
    }
    let drafts = generate_quiz_drafts(db, settings, unit_id).await?;
    store_initial_questions(db, unit_id, drafts)
}

/// 重新出题：当前这批题整批退役（只记边界、不删除，错题本/复习重做/作答记录都继续引用旧题），
/// 再生成一批新题。单元若已完成/已标记无需掌握则退回 reading、清空掌握度（等于撤销跳过标记），
/// 等新批次答完由 maybe_complete_unit 重算。
pub async fn regenerate_quiz_impl(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
) -> Result<Vec<QuizQuestion>, String> {
    let drafts = generate_quiz_drafts(db, settings, unit_id).await?;
    let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let questions = db
        .insert_quiz_batch(unit_id, &drafts, &at)
        .map_err(|e| e.to_string())?;
    Ok(questions.iter().map(question_to_public).collect())
}

async fn generate_quiz_drafts(
    db: &Db,
    settings: &LlmSettings,
    unit_id: i64,
) -> Result<Vec<llm::QuizDraft>, String> {
    let unit = db
        .get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    // 出题只喂净化后的正文：书上自带的思考题与提示（答案键）不能进 prompt
    let content = read_unit_content_for_llm(db, &unit)?;
    let knowledge_points = db
        .knowledge_points_of_unit(unit_id)
        .map_err(|e| e.to_string())?;

    let mut raw = llm::make_quiz(settings, &content, &knowledge_points).await?;
    let mut drafts = llm::normalize_quiz(&raw);
    if drafts.is_none() {
        // 形状不对时重试一次
        raw = llm::make_quiz(settings, &content, &knowledge_points).await?;
        drafts = llm::normalize_quiz(&raw);
    }
    drafts.ok_or_else(|| "AI 生成的题目格式不正确，请稍后重试".to_string())
}

fn store_initial_questions(
    db: &Db,
    unit_id: i64,
    drafts: Vec<llm::QuizDraft>,
) -> Result<Vec<QuizQuestion>, String> {
    let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let questions = db
        .insert_quiz_batch(unit_id, &drafts, &at)
        .map_err(|e| e.to_string())?;
    Ok(questions.iter().map(question_to_public).collect())
}

pub async fn submit_answer_impl(
    db: &Db,
    settings: &LlmSettings,
    question_id: i64,
    given_answer: &str,
) -> Result<GradeResult, String> {
    let question = db
        .get_question(question_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该题目")?;
    let qtype = QType::parse(&question.qtype).ok_or("题目数据异常")?;

    let (correct, explanation) = match qtype {
        QType::Mcq => (
            grade_mcq(given_answer, &question.answer, &question.options),
            question.explanation.clone(),
        ),
        QType::Short => {
            let unit = db
                .get_unit(question.unit_id)
                .map_err(|e| e.to_string())?
                .ok_or("未找到题目所属单元")?;
            // 判分同时看题目、示范回答和原文，避免把“不像参考答案”误当成“不理解”。
            let content = read_unit_content_for_llm(db, &unit)?;
            let (ok, comment) = llm::grade_short(
                settings,
                &content,
                &question.stem,
                &question.answer,
                given_answer,
            )
            .await?;
            (ok, comment)
        }
    };

    let now = today();
    let graded_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    db.store_answer(
        &question,
        given_answer,
        correct,
        &graded_at,
        &scheduler::due_date(now, 1),
        &scheduler::due_date(now, 0),
    )
    .map_err(|e| e.to_string())?;

    Ok(GradeResult {
        correct,
        reference_answer: question.answer.clone(),
        explanation,
    })
}

fn leading_letter(s: &str) -> Option<char> {
    let trimmed = s.trim();
    let mut chars = trimmed.chars();
    let letter = chars.next()?.to_ascii_lowercase();
    if !('a'..='d').contains(&letter) {
        return None;
    }
    match chars.next() {
        None => Some(letter),
        Some('.' | '．' | '、' | '）' | ')' | ':' | '：') => Some(letter),
        Some(c) if c.is_whitespace() => Some(letter),
        _ => None,
    }
}

/// 去掉选项开头的 "A." / "A、" 之类的字母前缀。
fn strip_option_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    let mut chars = trimmed.char_indices();
    if let Some((_, first)) = chars.next() {
        if first.is_ascii_alphabetic() {
            if let Some((i, second)) = chars.next() {
                if matches!(
                    second,
                    '.' | '．' | '、' | '）' | ')' | ':' | '：' | ' ' | '　'
                ) {
                    return trimmed[i + second.len_utf8()..].trim_start();
                }
            }
        }
    }
    trimmed
}

fn option_letter_by_text(text: &str, options: &[String]) -> Option<char> {
    let t = text.trim().to_lowercase();
    let bare = strip_option_prefix(text).trim().to_lowercase();
    for opt in options {
        if opt.trim().to_lowercase() == t {
            return leading_letter(opt);
        }
        let opt_bare = strip_option_prefix(opt).trim().to_lowercase();
        if !bare.is_empty() && opt_bare == bare {
            return leading_letter(opt);
        }
    }
    None
}

/// 单选题判分：接受 "A"、"a"、"A. 文本"、完整选项文本等写法（忽略大小写）。
fn grade_mcq(given: &str, answer: &str, options: &[String]) -> bool {
    let given_trim = given.trim();
    let answer_trim = answer.trim();
    if given_trim.is_empty() {
        return false;
    }
    if given_trim.eq_ignore_ascii_case(answer_trim) {
        return true;
    }

    let given_letter = leading_letter(given_trim);
    let answer_letter =
        leading_letter(answer_trim).or_else(|| option_letter_by_text(answer_trim, options));
    if let (Some(gl), Some(al)) = (given_letter, answer_letter) {
        if gl == al {
            return true;
        }
    }

    let given_bare = strip_option_prefix(given_trim).trim().to_lowercase();
    let answer_bare = strip_option_prefix(answer_trim).trim().to_lowercase();
    if !given_bare.is_empty() && given_bare == answer_bare {
        return true;
    }

    if let Some(al) = answer_letter {
        for opt in options {
            if leading_letter(opt) == Some(al) {
                let opt_bare = strip_option_prefix(opt).trim().to_lowercase();
                let opt_full = opt.trim().to_lowercase();
                if (!opt_bare.is_empty() && opt_bare == given_bare)
                    || opt_full == given_trim.to_lowercase()
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn get_unit_content_impl(db: &Db, unit_id: i64) -> Result<UnitContent, String> {
    let (row, book_title) = db
        .get_unit_with_book_title(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let content = read_unit_content(db, &row)?;
    Ok(UnitContent {
        unit: row_to_unit(&row),
        book_title,
        content,
    })
}

#[cfg(test)]
pub fn get_book_detail_impl(db: &Db, book_id: i64) -> Result<BookDetail, String> {
    get_book_detail_cached(db, book_id, None)
}

pub fn get_book_detail_cached(
    db: &Db,
    book_id: i64,
    cache: Option<&StructureCache>,
) -> Result<BookDetail, String> {
    let book = db
        .get_book(book_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到这本书")?;
    let rows = db.list_unit_rows(book_id).map_err(|e| e.to_string())?;
    let units: Vec<Unit> = rows.iter().map(row_to_unit).collect();
    let done = units
        .iter()
        .filter(|u| u.status == UnitStatus::Done || u.status == UnitStatus::Skipped)
        .count() as i64;
    let measured = cached_measurement(db, book_id, &rows, cache);
    let chapters = ingest::group_units_into_chapters(&measured)
        .into_iter()
        .filter_map(|g| {
            let first_unit_id = g.unit_ids.first().copied()?;
            let group_units: Vec<Unit> = g
                .unit_ids
                .iter()
                .filter_map(|id| units.iter().find(|u| u.id == *id).cloned())
                .collect();
            Some(ChapterGroup {
                title: g.title,
                first_unit_id,
                units: group_units,
            })
        })
        .collect();
    Ok(BookDetail {
        learning_goal: db.get_learning_goal(book_id).map_err(|e| e.to_string())?,
        resplit_unit_ids: db.list_resplit_units(book_id).map_err(|e| e.to_string())?,
        book: BookSummary {
            id: book.id,
            title: book.title,
            format: book.format,
            added_at: book.added_at,
            total_units: units.len() as i64,
            done_units: done,
            cover_path: None,
        },
        units,
        chapters,
    })
}

pub fn remove_book_impl(db: &Db, app_data_dir: &Path, book_id: i64) -> Result<(), String> {
    db.delete_book(book_id).map_err(|e| e.to_string())?;
    let dir = app_data_dir.join("books").join(book_id.to_string());
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

/// 「无需掌握」标记：skipped=true 置 skipped、清掌握度并删除该单元全部复习项（进度照计）；
/// 取消则回到 unread。从任何状态都允许标记；取消后复习项由下次领读登记幂等重建。
pub fn set_unit_skipped_impl(db: &Db, unit_id: i64, skipped: bool) -> Result<(), String> {
    db.get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let status = if skipped {
        UnitStatus::Skipped
    } else {
        UnitStatus::Unread
    };
    db.update_unit_progress(unit_id, status.as_str(), None)
        .map_err(|e| e.to_string())?;
    if skipped {
        db.delete_review_items_for_unit(unit_id)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 章级「无需掌握」：参数仍是 unit_id（解析所属章），对章内每个单元套用单元级逻辑。
pub fn set_chapter_skipped_impl(db: &Db, unit_id: i64, skipped: bool) -> Result<(), String> {
    let scope = resolve_chapter(db, unit_id)?;
    for (row, _) in &scope.units {
        set_unit_skipped_impl(db, row.id, skipped)?;
    }
    Ok(())
}

pub fn get_today_impl(db: &Db) -> Result<TodayPlan, String> {
    let today = today();
    let today_str = scheduler::due_date(today, 0);
    let due_reviews = db.list_due_reviews(&today_str).map_err(|e| e.to_string())?;
    let next_units = db
        .next_unread_units()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(book_id, book_title, unit)| UnitSuggestion {
            book_id,
            book_title,
            unit,
        })
        .collect();
    let reviewed_today = db
        .count_log_on(&today_str, "review")
        .map_err(|e| e.to_string())?;
    let due_total = reviewed_today + due_reviews.len() as i64;
    let streak = streak_days(db, today)?;
    Ok(TodayPlan {
        due_reviews,
        next_units,
        reviewed_today,
        due_total,
        streak_days: streak,
        goals: crate::study::daily_goals(db)?,
    })
}

/// 连续学习天数：今天没记录就从昨天起往前数，遇到第一个空档即止。
fn streak_days(db: &Db, today: chrono::NaiveDate) -> Result<i64, String> {
    let logged = |d: chrono::NaiveDate| -> Result<bool, String> {
        db.has_log_on(&scheduler::due_date(d, 0))
            .map_err(|e| e.to_string())
    };
    let mut day = if logged(today)? {
        today
    } else {
        today - chrono::Duration::days(1)
    };
    let mut streak = 0i64;
    for _ in 0..3650 {
        if !logged(day)? {
            break;
        }
        streak += 1;
        day -= chrono::Duration::days(1);
    }
    Ok(streak)
}

pub fn start_review_impl(db: &Db, item_id: i64) -> Result<ReviewTask, String> {
    let row: ReviewRow = db
        .get_review_item(item_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该复习项")?;
    let question = row
        .question_id
        .and_then(|qid| db.get_question(qid).ok().flatten())
        .as_ref()
        .map(question_to_public);
    Ok(ReviewTask {
        item: row.into(),
        question,
    })
}

pub fn submit_review_impl(db: &Db, item_id: i64, passed: bool) -> Result<(), String> {
    db.store_review_result(item_id, passed, today())
        .map_err(|e| e.to_string())
}

pub fn get_question_impl(db: &Db, question_id: i64) -> Result<QuizQuestion, String> {
    let row = db
        .get_question(question_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该题目")?;
    Ok(question_to_public(&row))
}

pub fn list_wrong_questions_impl(
    db: &Db,
    book_id: Option<i64>,
    unit_id: Option<i64>,
) -> Result<Vec<WrongQuestion>, String> {
    let rows = db
        .list_wrong_questions(book_id, unit_id)
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(Into::into).collect())
}

// ---------- Tauri 命令 ----------

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<LlmSettings, String> {
    Ok(load_settings(&state.app_data_dir))
}

#[tauri::command]
pub fn save_settings(state: State<'_, AppState>, settings: LlmSettings) -> Result<(), String> {
    save_settings_to(&state.app_data_dir, &settings)
}

/// 取走一条"模型不支持思考参数"的提示；前端在 AI 动作结束后调用并展示。
#[tauri::command]
pub fn take_thinking_notice() -> Option<String> {
    llm::take_thinking_notice()
}

#[tauri::command]
pub async fn test_llm_connection(settings: LlmSettings) -> Result<ConnectionTestResult, String> {
    Ok(match llm::ping(&settings).await {
        Ok(()) => ConnectionTestResult {
            ok: true,
            message: "连接成功，模型可用".to_string(),
        },
        Err(e) => ConnectionTestResult {
            ok: false,
            message: e,
        },
    })
}

#[tauri::command]
pub async fn import_book(state: State<'_, AppState>, path: String) -> Result<BookSummary, String> {
    let db = state.db.clone();
    let data_dir = state.app_data_dir.clone();
    let summary = tokio::task::spawn_blocking(move || {
        ingest::import_book(&db, &data_dir, &path).map_err(|e| format!("导入书籍失败：{e}"))
    })
    .await
    .map_err(|e| format!("导入任务失败：{e}"))??;
    let book_id = summary.id;
    state.db.mark_books_dirty();
    invalidate_structure_cache(&state, Some(book_id));
    Ok(summary)
}

#[tauri::command]
pub async fn list_books(state: State<'_, AppState>) -> Result<Vec<BookSummary>, String> {
    let mut books = state.db.list_books().map_err(|e| e.to_string())?;
    // 封面不入库：按约定查 books/<id>/cover.*，FASTPATH 直接返回；
    // EPUB 老书首次列到书架时从源文件当场提取补建。
    for b in &mut books {
        if let Ok(Some(src)) = state.db.get_book_source_path(b.id) {
            let src_path = resolve_data_path(&state.db, &src);
            b.cover_path =
                ingest::ensure_book_cover(&state.app_data_dir, b.id, &src_path, &b.format);
        }
    }
    Ok(books)
}

#[tauri::command]
pub fn remove_book(state: State<'_, AppState>, book_id: i64) -> Result<(), String> {
    remove_book_impl(&state.db, &state.app_data_dir, book_id)?;
    state.db.mark_books_dirty();
    invalidate_structure_cache(&state, Some(book_id));
    Ok(())
}

#[tauri::command]
pub async fn get_book_detail(
    state: State<'_, AppState>,
    book_id: i64,
) -> Result<BookDetail, String> {
    let db = state.db.clone();
    let data_dir = state.app_data_dir.clone();
    let cache = state.structure_cache.clone();
    tokio::task::spawn_blocking(move || {
        let mut detail = get_book_detail_cached(&db, book_id, Some(&cache))?;
        if let Ok(Some(src)) = db.get_book_source_path(book_id) {
            let src_path = resolve_data_path(&db, &src);
            detail.book.cover_path =
                ingest::ensure_book_cover(&data_dir, book_id, &src_path, &detail.book.format);
        }
        Ok(detail)
    })
    .await
    .map_err(|e| format!("读取书详情失败：{e}"))?
}

#[tauri::command]
pub fn set_unit_skipped(
    state: State<'_, AppState>,
    unit_id: i64,
    skipped: bool,
) -> Result<(), String> {
    set_unit_skipped_impl(&state.db, unit_id, skipped)
}

#[tauri::command]
pub fn set_chapter_skipped(
    state: State<'_, AppState>,
    unit_id: i64,
    skipped: bool,
) -> Result<(), String> {
    set_chapter_skipped_impl(&state.db, unit_id, skipped)
}

#[tauri::command]
pub async fn search_book(
    state: State<'_, AppState>,
    book_id: i64,
    query: String,
) -> Result<Vec<SearchHit>, String> {
    let db = state.db.clone();
    let cache = state.structure_cache.clone();
    tokio::task::spawn_blocking(move || {
        let rows = db.list_unit_rows(book_id).map_err(|e| e.to_string())?;
        let titles = cached_measurement(&db, book_id, &rows, Some(&cache))
            .into_iter()
            .map(|(_, _, title, _)| title)
            .collect::<Vec<_>>();
        crate::study::search_book(&db, book_id, &query).map(|mut hits| {
            for hit in &mut hits {
                if let Some((index, _)) = rows
                    .iter()
                    .enumerate()
                    .find(|(_, row)| row.id == hit.unit_id)
                {
                    if let Some(title) = titles.get(index) {
                        hit.chapter_title = title.clone();
                    }
                }
            }
            hits
        })
    })
    .await
    .map_err(|e| format!("搜索任务失败：{e}"))?
}

#[tauri::command]
pub fn set_learning_goal(
    state: State<'_, AppState>,
    book_id: i64,
    weeks: i64,
) -> Result<(), String> {
    state
        .db
        .get_book(book_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到这本书")?;
    state
        .db
        .set_learning_goal(book_id, weeks, &chrono::Local::now().to_rfc3339())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_learning_goal(state: State<'_, AppState>, book_id: i64) -> Result<(), String> {
    state
        .db
        .delete_learning_goal(book_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn preview_resplit(
    state: State<'_, AppState>,
    unit_id: i64,
    target_chars: usize,
) -> Result<ResplitPreview, String> {
    let scope = resolve_chapter(&state.db, unit_id)?;
    state
        .db
        .preview_resplit(unit_id, &scope.chapter_title, target_chars)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resplit_unit(
    state: State<'_, AppState>,
    unit_id: i64,
    target_chars: usize,
) -> Result<Vec<Unit>, String> {
    let row = state
        .db
        .get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let out = resplit_unit_impl(&state.db, unit_id, target_chars)?;
    invalidate_structure_cache(&state, Some(row.book_id));
    Ok(out)
}

pub fn resplit_unit_impl(db: &Db, unit_id: i64, target_chars: usize) -> Result<Vec<Unit>, String> {
    let unit = db
        .get_unit(unit_id)
        .map_err(|e| e.to_string())?
        .ok_or("未找到该单元")?;
    let rows = db.list_unit_rows(unit.book_id).map_err(|e| e.to_string())?;
    let titles = book_unit_group_titles(db, unit.book_id, &rows);
    let index = rows
        .iter()
        .position(|row| row.id == unit_id)
        .ok_or("未找到该单元")?;
    let chapter_title = titles[index].clone();
    let snapshot: std::collections::HashMap<i64, String> = if db
        .has_chapter_overrides(unit.book_id)
        .map_err(|e| e.to_string())?
    {
        std::collections::HashMap::new()
    } else {
        rows.iter()
            .zip(titles)
            .map(|(row, title)| (row.id, title))
            .collect()
    };
    let created_at = chrono::Local::now().to_rfc3339();
    let result = db
        .resplit_unit(
            unit_id,
            &chapter_title,
            target_chars,
            &created_at,
            Some(&snapshot),
        )
        .map_err(|e| e.to_string())?;
    db.mark_books_dirty();
    Ok(result)
}

#[tauri::command]
pub fn undo_resplit(state: State<'_, AppState>, unit_id: i64) -> Result<Vec<Unit>, String> {
    let book_id = state
        .db
        .get_unit(unit_id)
        .ok()
        .flatten()
        .map(|unit| unit.book_id);
    let result = state.db.undo_resplit(unit_id).map_err(|e| e.to_string())?;
    state.db.mark_books_dirty();
    invalidate_structure_cache(&state, book_id);
    Ok(result)
}

#[tauri::command]
pub fn get_today(state: State<'_, AppState>) -> Result<TodayPlan, String> {
    get_today_impl(&state.db)
}

#[tauri::command]
pub fn get_unit_content(state: State<'_, AppState>, unit_id: i64) -> Result<UnitContent, String> {
    get_unit_content_impl(&state.db, unit_id)
}

#[tauri::command]
pub async fn start_reading(
    state: State<'_, AppState>,
    unit_id: i64,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<ReadingSession, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_explain = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    start_reading_impl(&state.db, &settings, unit_id, &mut on_explain).await
}

#[tauri::command]
pub async fn ask(
    state: State<'_, AppState>,
    unit_id: i64,
    question: String,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<String, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_delta = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    ask_impl(&state.db, &settings, unit_id, &question, &mut on_delta).await
}

#[tauri::command]
pub async fn ask_selection(
    state: State<'_, AppState>,
    unit_id: i64,
    quote: String,
    question: String,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<String, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_delta = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    ask_selection_impl(
        &state.db,
        &settings,
        unit_id,
        &quote,
        &question,
        &mut on_delta,
    )
    .await
}

#[tauri::command]
pub async fn get_chapter_content(
    state: State<'_, AppState>,
    unit_id: i64,
) -> Result<ChapterContent, String> {
    let db = state.db.clone();
    let cache = state.structure_cache.clone();
    tokio::task::spawn_blocking(move || get_chapter_content_impl_cached(&db, unit_id, &cache))
        .await
        .map_err(|e| format!("加载章节失败：{e}"))?
}

#[tauri::command]
pub async fn start_chapter_reading(
    state: State<'_, AppState>,
    unit_id: i64,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<ReadingSession, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_explain = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    start_chapter_reading_with_cache(
        &state.db,
        &settings,
        unit_id,
        Some(&state.structure_cache),
        &mut on_explain,
    )
    .await
}

#[tauri::command]
pub async fn ask_chapter(
    state: State<'_, AppState>,
    unit_id: i64,
    question: String,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<String, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_delta = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    ask_chapter_cached_impl(
        &state.db,
        &settings,
        unit_id,
        &question,
        Some(&state.structure_cache),
        &mut on_delta,
    )
    .await
}

#[tauri::command]
pub async fn ask_chapter_selection(
    state: State<'_, AppState>,
    unit_id: i64,
    quote: String,
    question: String,
    history: Option<Vec<llm::ChatTurn>>,
    on_progress: tauri::ipc::Channel<String>,
) -> Result<String, String> {
    let settings = load_settings(&state.app_data_dir);
    let mut on_delta = |d: &str| {
        let _ = on_progress.send(d.to_string());
    };
    ask_chapter_selection_cached_impl(
        &state.db,
        &settings,
        unit_id,
        &quote,
        &question,
        history.as_deref(),
        Some(&state.structure_cache),
        &mut on_delta,
    )
    .await
}

#[tauri::command]
pub async fn generate_quiz(
    state: State<'_, AppState>,
    unit_id: i64,
) -> Result<Vec<QuizQuestion>, String> {
    let settings = load_settings(&state.app_data_dir);
    generate_quiz_impl(&state.db, &settings, unit_id).await
}

#[tauri::command]
pub async fn regenerate_quiz(
    state: State<'_, AppState>,
    unit_id: i64,
) -> Result<Vec<QuizQuestion>, String> {
    let settings = load_settings(&state.app_data_dir);
    regenerate_quiz_impl(&state.db, &settings, unit_id).await
}

#[tauri::command]
pub async fn submit_answer(
    state: State<'_, AppState>,
    question_id: i64,
    given_answer: String,
) -> Result<GradeResult, String> {
    let settings = load_settings(&state.app_data_dir);
    submit_answer_impl(&state.db, &settings, question_id, &given_answer).await
}

#[tauri::command]
pub fn start_review(state: State<'_, AppState>, item_id: i64) -> Result<ReviewTask, String> {
    start_review_impl(&state.db, item_id)
}

#[tauri::command]
pub fn submit_review(state: State<'_, AppState>, item_id: i64, passed: bool) -> Result<(), String> {
    submit_review_impl(&state.db, item_id, passed)
}

#[tauri::command]
pub fn get_question(state: State<'_, AppState>, question_id: i64) -> Result<QuizQuestion, String> {
    get_question_impl(&state.db, question_id)
}

#[tauri::command]
pub fn list_wrong_questions(
    state: State<'_, AppState>,
    book_id: Option<i64>,
    unit_id: Option<i64>,
) -> Result<Vec<WrongQuestion>, String> {
    list_wrong_questions_impl(&state.db, book_id, unit_id)
}

// ---------- WebDAV 备份/同步 ----------
//
// 语义是**快照覆盖**，不是合并：webdav.json 里的凭据永不入包、永不上传。
// 恢复走 db.restore_from_file 的 backup API 热覆盖（不换文件、不重启）。

#[tauri::command]
pub fn get_sync_settings(state: State<'_, AppState>) -> Result<WebDavSettings, String> {
    Ok(crate::sync::load_webdav_settings(&state.app_data_dir))
}

#[tauri::command]
pub fn save_sync_settings(
    state: State<'_, AppState>,
    settings: WebDavSettings,
) -> Result<(), String> {
    crate::sync::save_webdav_settings(&state.app_data_dir, &settings)
}

/// 试连接：建目录 + 写探测文件 + 读回。只做 PROPFIND 不够，很多服务器能读不能写。
#[tauri::command]
pub async fn test_sync_connection(
    settings: WebDavSettings,
) -> Result<ConnectionTestResult, String> {
    Ok(match crate::sync::test_connection(&settings).await {
        Ok(msg) => ConnectionTestResult {
            ok: true,
            message: msg,
        },
        Err(e) => ConnectionTestResult {
            ok: false,
            message: e,
        },
    })
}

/// 本地当前状态（备份前/恢复前的对比基准）
#[tauri::command]
pub fn get_sync_local_stats(state: State<'_, AppState>) -> Result<LocalStats, String> {
    crate::sync::local_stats(&state.db)
}

/// 手动备份。`with_books=true` 时连 books/ 一起打（体积取决于书），否则只打进度（随答题量增长）。
#[tauri::command]
pub async fn sync_upload(
    state: State<'_, AppState>,
    settings: WebDavSettings,
    with_books: bool,
) -> Result<SyncResult, String> {
    let _guard = state.sync_lock.lock().await;
    let r = if with_books {
        crate::sync::upload_full(&state.db, &state.app_data_dir, &settings).await
    } else {
        crate::sync::upload_db_only(&state.db, &state.app_data_dir, &settings).await
    };
    match r {
        Ok((message, bytes)) => Ok(SyncResult {
            ok: true,
            message,
            bytes,
        }),
        Err(e) => Err(e),
    }
}

/// 列远端快照（带 manifest 预览，供恢复前选哪一份）
#[tauri::command]
pub async fn sync_list_remote(settings: WebDavSettings) -> Result<Vec<RemoteSnapshot>, String> {
    crate::sync::list_remote(&settings).await
}

/// 从远端恢复。`backup_current` 为真时先把当前库存成本地副本
/// （`ai_teacher.db.before-restore`），恢复错了还能找回来。
#[tauri::command]
pub async fn sync_restore(
    state: State<'_, AppState>,
    settings: WebDavSettings,
    key: String,
    backup_current: bool,
) -> Result<SyncResult, String> {
    let _guard = state.sync_lock.lock().await;
    match crate::sync::download_and_restore(
        &state.db,
        &state.app_data_dir,
        &settings,
        &key,
        backup_current,
    )
    .await
    {
        Ok(message) => {
            invalidate_structure_cache(&state, None);
            Ok(SyncResult {
                ok: true,
                message,
                bytes: 0,
            })
        }
        Err(e) => Err(e),
    }
}

/// 自动同步：本地有未同步的写操作时静默上传进度包。
/// 返回 None 表示"没什么要传的"（脏标记本来就是清的）。
#[tauri::command]
pub async fn sync_auto_flush(state: State<'_, AppState>) -> Result<Option<SyncResult>, String> {
    let settings = crate::sync::load_webdav_settings(&state.app_data_dir);
    if !settings.enabled || !settings.is_configured() {
        return Ok(None);
    }
    if !state.db.is_dirty() && !state.db.books_dirty() {
        return Ok(None);
    }
    let lock_guard = state.sync_lock.lock().await;
    if !state.db.is_dirty() && !state.db.books_dirty() {
        return Ok(None);
    }
    let result = if state.db.books_dirty() {
        crate::sync::upload_with_seq(
            &state.db,
            &state.app_data_dir,
            &settings,
            crate::sync::PackMode::WithBooks,
        )
        .await
    } else {
        crate::sync::upload_with_seq(
            &state.db,
            &state.app_data_dir,
            &settings,
            crate::sync::PackMode::DbOnly,
        )
        .await
    };
    drop(lock_guard);
    match result {
        Ok((message, bytes)) => Ok(Some(SyncResult {
            ok: true,
            message,
            bytes,
        })),
        // 失败路径没有确认任何序号，原有脏版本自然保留，下次仍会重试。
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ai-teacher-cmd-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 建一本书、一个单元，单元正文写到临时文件。
    /// 正文 2550 字：按"约每 500 字 1 题"的规则正好 5 题，与既有断言一致。
    fn setup_unit(tag: &str) -> (Db, PathBuf, i64) {
        let dir = temp_dir(tag);
        let db = Db::open_in_memory().unwrap();
        let content = "学习内容：记忆的编码、存储与提取。".repeat(150);
        let file = dir.join("unit_0.txt");
        std::fs::write(&file, &content).unwrap();
        let book_id = db
            .insert_book("测试书", "/tmp/测试书.md", "md", "2026-10-06")
            .unwrap();
        let unit_id = db
            .insert_unit(book_id, 0, "第一章", file.to_string_lossy().as_ref())
            .unwrap();
        (db, dir, unit_id)
    }

    fn opts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resplit_preserves_chapter_scope_and_search_offsets() {
        let (db, dir, uid) = setup_unit("resplit-chapter-scope");
        let detail = get_book_detail_impl(&db, db.get_unit(uid).unwrap().unwrap().book_id).unwrap();
        let title = detail.chapters[0].title.clone();
        let original_content = get_chapter_content_impl(&db, uid).unwrap().segments[0]
            .content
            .clone();
        let updated = resplit_unit_impl(&db, uid, 1000).unwrap();
        assert!(updated.len() > 1);
        assert_eq!(updated[0].id, uid);
        let content = get_chapter_content_impl(&db, updated.last().unwrap().id).unwrap();
        assert_eq!(content.chapter_title, title);
        assert_eq!(
            content
                .segments
                .iter()
                .map(|s| s.content.as_str())
                .collect::<String>(),
            original_content
        );
        let hits = crate::study::search_book(&db, detail.book.id, "记忆").unwrap();
        assert!(!hits.is_empty());
        let first_body_hit = hits.iter().find(|h| !h.title_search).unwrap();
        let body = &content
            .segments
            .iter()
            .find(|s| s.unit.id == first_body_hit.unit_id)
            .unwrap()
            .content
            .chars()
            .collect::<Vec<_>>();
        assert_eq!(
            body[first_body_hit.start..first_body_hit.end]
                .iter()
                .collect::<String>(),
            first_body_hit.quote
        );
        let restored = db.undo_resplit(uid).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            get_chapter_content_impl(&db, uid).unwrap().segments[0].content,
            original_content
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn learning_goal_persists_into_today_plan() {
        let (db, dir, uid) = setup_unit("goal-today");
        let book = db.get_unit(uid).unwrap().unwrap().book_id;
        db.set_learning_goal(book, 1, &chrono::Local::now().to_rfc3339())
            .unwrap();
        let today = get_today_impl(&db).unwrap();
        assert_eq!(today.goals.len(), 1);
        assert_eq!(today.goals[0].book_id, book);
        assert_eq!(today.goals[0].today_units[0].id, uid);
        db.record_unit_started(uid, book, &scheduler::due_date(super::today(), 0))
            .unwrap();
        let today = get_today_impl(&db).unwrap();
        assert_eq!(today.goals[0].completed_today, 1);
        assert_eq!(
            today.goals[0].today_units.len(),
            0,
            "当日配额完成后不重复安排"
        );
        db.delete_learning_goal(book).unwrap();
        assert!(get_today_impl(&db).unwrap().goals.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn goal_quota_skips_units_already_started_today() {
        // start_reading 只把 unread 推成 reading，不会让小节变成 done；若今日配额只按
        // status 过滤，已经开始阅读的那一节会既计入 completed_today 又再次出现在待读列表里。
        let (db, dir, first) = setup_unit("goal-quota-repeat");
        let book = db.get_unit(first).unwrap().unwrap().book_id;
        for index in 1..14 {
            let file = dir.join(format!("unit_{index}.txt"));
            std::fs::write(&file, format!("第 {index} 节正文。")).unwrap();
            db.insert_unit(
                book,
                index,
                &format!("第 {} 节", index + 1),
                file.to_str().unwrap(),
            )
            .unwrap();
        }
        db.set_learning_goal(book, 1, &chrono::Local::now().to_rfc3339())
            .unwrap();

        let today = scheduler::due_date(super::today(), 0);
        let plan = get_today_impl(&db).unwrap();
        let goal = &plan.goals[0];
        assert!(
            goal.daily_target >= 2,
            "14 个小节 / 7 天每天应至少排 2 节，实际 {}",
            goal.daily_target
        );
        assert_eq!(goal.today_units[0].id, first);
        let remaining_before = goal.remaining_units;
        let target_before = goal.daily_target;

        // 首次领读：把首个小节推到 reading 并登记今日完成。
        db.update_unit_progress(first, "reading", None).unwrap();
        db.record_unit_started(first, book, &today).unwrap();

        let plan = get_today_impl(&db).unwrap();
        let goal = &plan.goals[0];
        assert_eq!(goal.completed_today, 1);
        assert_eq!(
            goal.remaining_units, remaining_before,
            "正在学的小节只计一次"
        );
        db.update_unit_progress(first, "done", Some(1.0)).unwrap();
        let goal = get_today_impl(&db).unwrap().goals[0].clone();
        assert_eq!(
            goal.remaining_units,
            remaining_before - 1,
            "完成后真正从剩余总量扣除"
        );
        assert!(goal.completed_today > 0);
        assert_eq!(goal.daily_target, target_before, "做完题后当日配额不能回缩");
        assert!(
            !goal.today_units.iter().any(|unit| unit.id == first),
            "今天已经开始阅读的小节不应再次出现在配额里，实际 {:?}",
            goal.today_units.iter().map(|u| u.id).collect::<Vec<_>>()
        );
        assert_eq!(
            goal.today_units.len(),
            usize::try_from(goal.daily_target - 1).unwrap(),
            "排除已读小节后仍要补足剩余配额"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn quiz_content_excludes_book_exercises_and_answer_key() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        // 教辅型书的真实形态：正文里带着「思考题」和 `> 提示：`（逐题答案）。
        // 若把这段原样喂给出题，模型会直接抄题、并把答案键改写成语义单一的"参考答案"。
        let dir = temp_dir("quiz-strip-exercises");
        let mut content =
            String::from("## 1.2 打架的三种方式\n\n正文讲三种冲突：批内拖慢、排队、并行度耦合。\n");
        content.push_str(&"补充正文，说明两阶段对 GPU 的口味不同。".repeat(70));
        content.push_str(
            "\n### 第 1 章思考题\n\
             1. 这三条冲突里，唯一能用调度器压住的是哪一条？\n\
             2. 你会优先保 TTFT 还是 ITL？\n\
             > 提示：第 1 题：批内拖慢。第 2 题：保 ITL 烧 decode 大 batch。\n\
             ## 1.3 chunked prefill\n\
             正文讲切块与 ITL 上限。\n",
        );
        let file = dir.join("unit_0.txt");
        std::fs::write(&file, &content).unwrap();
        let db = Db::open_in_memory().unwrap();
        let book_id = db
            .insert_book("测试书", "/tmp/测试书.md", "md", "2026-10-06")
            .unwrap();
        let unit_id = db
            .insert_unit(book_id, 0, "第一章", file.to_string_lossy().as_ref())
            .unwrap();

        let unit = db.get_unit(unit_id).unwrap().unwrap();
        let for_llm = read_unit_content_for_llm(&db, &unit).unwrap();
        // 净化后的正文里不能再出现书上的题目与答案键
        assert!(
            !for_llm.contains("思考题"),
            "习题标题不该进 prompt：{for_llm}"
        );
        assert!(
            !for_llm.contains("你会优先保 TTFT"),
            "原题题干不该进 prompt"
        );
        assert!(!for_llm.contains("提示："), "答案键不该进 prompt");
        assert!(
            !for_llm.contains("保 ITL 烧 decode 大 batch"),
            "答案内容不该进 prompt"
        );
        // 知识正文必须保留
        assert!(for_llm.contains("批内拖慢"));
        assert!(for_llm.contains("## 1.3 chunked prefill"));

        // 展示用的正文保持原样：阅读页仍要看到完整单元（含习题）
        let shown = read_unit_content(&db, &unit).unwrap();
        assert!(shown.contains("思考题"), "阅读页应保留完整正文");
        assert!(shown.contains("提示："));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_reading_creates_review_items_idempotently() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("reading");
        let settings = LlmSettings::default();

        let session = start_reading_impl(&db, &settings, unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(session.knowledge_points.len(), 3);
        assert!(session.explanation.contains("背景引入"));

        let unit = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(unit.status, "reading");

        let tomorrow = scheduler::due_date(today(), 1);
        let items = db.list_due_reviews(&tomorrow).unwrap();
        assert_eq!(items.len(), 3);
        assert!(items.iter().all(|i| i.question_id.is_none()));
        assert!(items.iter().all(|i| i.unit_title == "第一章"));

        // 再次进入：不重复创建复习项
        let _ = start_reading_impl(&db, &settings, unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(db.list_due_reviews(&tomorrow).unwrap().len(), 3);
        assert!(db.has_review_items(unit_id).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_reading_keeps_done_status() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("reading-done");
        db.update_unit_progress(unit_id, "done", Some(0.9)).unwrap();
        start_reading_impl(&db, &LlmSettings::default(), unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        let unit = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(unit.status, "done");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skipped_unit_counts_progress_and_clears_review_items() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("skip-unit");
        let settings = LlmSettings::default();
        // 领读登记后会产生复习项
        start_reading_impl(&db, &settings, unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        assert!(db.has_review_items(unit_id).unwrap());

        // 标记无需掌握：状态 skipped、掌握度清空、复习项删除、进度照计
        set_unit_skipped_impl(&db, unit_id, true).unwrap();
        let unit = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(unit.status, "skipped");
        assert_eq!(unit.mastery, None);
        assert!(!db.has_review_items(unit_id).unwrap());
        let books = db.list_books().unwrap();
        assert_eq!((books[0].total_units, books[0].done_units), (1, 1));

        // 领读不回退 skipped
        start_reading_impl(&db, &settings, unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(db.get_unit(unit_id).unwrap().unwrap().status, "skipped");

        // 撤销标记回到 unread、进度回落；不存在的单元报错
        set_unit_skipped_impl(&db, unit_id, false).unwrap();
        assert_eq!(db.get_unit(unit_id).unwrap().unwrap().status, "unread");
        assert_eq!(db.list_books().unwrap()[0].done_units, 0);
        assert!(set_unit_skipped_impl(&db, 9999, true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn set_chapter_skipped_marks_whole_chapter() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, ids) = setup_chapter_book("skip-chapter");
        // 第一章领读后整章标记
        start_chapter_reading_impl(&db, &LlmSettings::default(), ids[0], &mut |_: &str| {})
            .await
            .unwrap();
        set_chapter_skipped_impl(&db, ids[0], true).unwrap();
        for uid in &ids[0..2] {
            let u = db.get_unit(*uid).unwrap().unwrap();
            assert_eq!(u.status, "skipped");
            assert!(!db.has_review_items(*uid).unwrap());
        }
        // 下一章不受影响；详情页进度计入 skipped
        assert_eq!(db.get_unit(ids[2]).unwrap().unwrap().status, "unread");
        let book_id = db.get_unit(ids[0]).unwrap().unwrap().book_id;
        let detail = get_book_detail_impl(&db, book_id).unwrap();
        assert_eq!((detail.book.total_units, detail.book.done_units), (3, 2));

        // 从章内第二节进入也能取消整章标记
        set_chapter_skipped_impl(&db, ids[1], false).unwrap();
        assert_eq!(db.get_unit(ids[0]).unwrap().unwrap().status, "unread");
        assert_eq!(db.get_unit(ids[1]).unwrap().unwrap().status, "unread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn regenerate_quiz_retires_batch_and_keeps_history() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("regen");
        let settings = LlmSettings::default();
        let old = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        // 答错一题：留下作答记录和错题复习项
        submit_answer_impl(&db, &settings, old[0].id, "明显错误的选项")
            .await
            .unwrap();

        let new = regenerate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        assert_eq!(new.len(), 5);
        assert!(new.iter().all(|q| !old.iter().any(|o| o.id == q.id)));
        // 旧题不删除（错题本/重练继续引用）；活跃列表与计数只看新批次
        assert!(db.get_question(old[0].id).unwrap().is_some());
        let old_ids: Vec<i64> = old.iter().map(|q| q.id).collect();
        assert!(db
            .list_questions(unit_id)
            .unwrap()
            .iter()
            .all(|q| !old_ids.contains(&q.id)));
        assert_eq!(db.count_questions(unit_id).unwrap(), 5);
        // 旧批次的作答记录不计入新批次完成度
        assert!(db.latest_attempts(unit_id).unwrap().is_empty());

        // 新批次全部答完 → 重新完成并重算掌握度（mock 单选答案依次 A/B/C，简答答满 10 字算对）
        let letters = ["A", "B", "C"];
        let mut mcq_i = 0;
        for q in &new {
            let ans = if q.qtype == QType::Mcq {
                let a = letters[mcq_i].to_string();
                mcq_i += 1;
                a
            } else {
                "这是一段足够长的简答回答".to_string()
            };
            submit_answer_impl(&db, &settings, q.id, &ans)
                .await
                .unwrap();
        }
        let u = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(u.status, "done");
        assert_eq!(u.mastery, Some(1.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn regenerate_quiz_reverts_done_and_skipped() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("regen-status");
        let settings = LlmSettings::default();
        generate_quiz_impl(&db, &settings, unit_id).await.unwrap();

        // skipped → reading、清空掌握度（等于撤销跳过标记）
        set_unit_skipped_impl(&db, unit_id, true).unwrap();
        regenerate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        let u = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(u.status, "reading");
        assert_eq!(u.mastery, None);

        // done 同样回退
        db.update_unit_progress(unit_id, "done", Some(1.0)).unwrap();
        regenerate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        let u = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(u.status, "reading");
        assert_eq!(u.mastery, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quiz_flow_wrong_answer_creates_review_and_completes_unit() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("quiz");
        let settings = LlmSettings::default();

        let questions = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        assert_eq!(questions.len(), 5);
        let mcq: Vec<&QuizQuestion> = questions.iter().filter(|q| q.qtype == QType::Mcq).collect();
        let short: Vec<&QuizQuestion> = questions
            .iter()
            .filter(|q| q.qtype == QType::Short)
            .collect();
        assert_eq!(mcq.len(), 3);
        assert_eq!(short.len(), 2);
        assert!(mcq.iter().all(|q| q.options.len() == 4));
        // 序列化给前端的题目不包含答案
        for q in &questions {
            let json = serde_json::to_string(q).unwrap();
            assert!(!json.contains("\"answer\""));
            assert!(!json.contains("\"explanation\""));
        }

        // 再次生成：直接返回已入库的题目
        let again = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        assert_eq!(again.len(), 5);
        assert_eq!(again[0].id, questions[0].id);

        // 答题：3 对 2 错
        let r1 = submit_answer_impl(&db, &settings, mcq[0].id, "A")
            .await
            .unwrap();
        assert!(r1.correct);
        assert!(!r1.reference_answer.is_empty());
        let r2 = submit_answer_impl(&db, &settings, mcq[1].id, "A")
            .await
            .unwrap();
        assert!(!r2.correct, "第二题正确答案是 B");
        let r3 = submit_answer_impl(&db, &settings, mcq[2].id, "c")
            .await
            .unwrap();
        assert!(r3.correct, "大小写不敏感");
        let r4 = submit_answer_impl(&db, &settings, short[0].id, "不会")
            .await
            .unwrap();
        assert!(!r4.correct);
        assert_eq!(r4.explanation, "mock 点评：说说你依据的关键条件和推理。");

        // 还有 1 题未答，单元未完成（做题本身不改变 unread 状态）
        let unit = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(unit.status, "unread");

        let r5 = submit_answer_impl(
            &db,
            &settings,
            short[1].id,
            "这是一段足够长的回答，阐述了知识点的核心含义。",
        )
        .await
        .unwrap();
        assert!(r5.correct);

        // 全部作答 → 完成，掌握度 3/5
        let unit = db.get_unit(unit_id).unwrap().unwrap();
        assert_eq!(unit.status, "done");
        let mastery = unit.mastery.unwrap();
        assert!((mastery - 0.6).abs() < 1e-9, "mastery = {mastery}");

        // 错题生成两条复习项（created_from = wrong），指向对应题目
        let tomorrow = scheduler::due_date(today(), 1);
        let due = db.list_due_reviews(&tomorrow).unwrap();
        assert_eq!(due.len(), 2);
        assert!(due.iter().all(|i| i.question_id.is_some()));
        assert!(due.iter().any(|i| i.question_id == Some(mcq[1].id)));
        assert!(due.iter().any(|i| i.question_id == Some(short[0].id)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 题量随单元正文字数浮动（约每 500 字 1 题，3–8 题封顶），不再固定 5 题
    #[tokio::test]
    async fn quiz_count_scales_with_unit_length() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let dir = temp_dir("quiz-count");
        let db = Db::open_in_memory().unwrap();
        let settings = LlmSettings::default();
        let book_id = db
            .insert_book("测试书", "/tmp/测试书.md", "md", "2026-10-06")
            .unwrap();
        // (字数, 期望总题数, 期望单选数)：680 字 → 3 题；2550 字 → 5 题；4420 字 → 8 题（封顶）
        for (i, (chars, want_total, want_mcq)) in [(680, 3, 2), (2550, 5, 3), (4420, 8, 5)]
            .into_iter()
            .enumerate()
        {
            let file = dir.join(format!("unit_{i}.txt"));
            std::fs::write(&file, "学".repeat(chars)).unwrap();
            let unit_id = db
                .insert_unit(book_id, i as i64, "第一章", file.to_string_lossy().as_ref())
                .unwrap();
            let questions = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
            assert_eq!(
                questions.len(),
                want_total,
                "{chars} 字单元应出 {want_total} 题"
            );
            assert_eq!(
                questions.iter().filter(|q| q.qtype == QType::Mcq).count(),
                want_mcq
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wrong_answer_upserts_existing_review_item() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("upsert");
        let settings = LlmSettings::default();
        let questions = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        let q = &questions[0];

        submit_answer_impl(&db, &settings, q.id, "错误答案")
            .await
            .unwrap();
        let tomorrow = scheduler::due_date(today(), 1);
        assert_eq!(db.list_due_reviews(&tomorrow).unwrap().len(), 1);

        // 推进该复习项，然后再答错一次：应重置同一条而不是新增
        let item_id = db.list_due_reviews(&tomorrow).unwrap()[0].id;
        db.update_review_schedule(item_id, 4, 2.4, 15, "2026-12-01")
            .unwrap();
        submit_answer_impl(&db, &settings, q.id, "再次错误")
            .await
            .unwrap();
        assert_eq!(db.list_due_reviews(&tomorrow).unwrap().len(), 1);
        let row = db.get_review_item(item_id).unwrap().unwrap();
        assert_eq!((row.reps, row.interval_days), (0, 1));
        assert_eq!(row.due_date, tomorrow);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ask_impl_returns_mock_answer() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("ask");
        let mut deltas: Vec<String> = Vec::new();
        let out = ask_impl(
            &db,
            &LlmSettings::default(),
            unit_id,
            "什么是记忆？",
            &mut |d: &str| deltas.push(d.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(out, "mock 回答：什么是记忆？");
        assert!(deltas.len() >= 2, "mock 回答应分多段推送");
        assert_eq!(deltas.concat(), out);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_reading_streams_deltas_and_saves_summary() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("streaming");
        let settings = LlmSettings::default();

        let mut deltas: Vec<String> = Vec::new();
        let session = start_reading_impl(&db, &settings, unit_id, &mut |d: &str| {
            deltas.push(d.to_string());
        })
        .await
        .unwrap();
        assert!(deltas.len() >= 2, "mock 讲解应分多段推送");
        assert_eq!(deltas.concat(), session.explanation);
        assert_eq!(
            db.get_unit_summary(unit_id).unwrap().as_deref(),
            Some("mock 摘要")
        );

        // 第二次进入同一单元：不报错，已有摘要不被覆盖
        db.upsert_unit_summary(unit_id, "手工摘要", "2026-10-06 12:00:00")
            .unwrap();
        start_reading_impl(&db, &settings, unit_id, &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(
            db.get_unit_summary(unit_id).unwrap().as_deref(),
            Some("手工摘要")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ask_selection_impl_streams_mock_answer() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("selection");
        let mut deltas: Vec<String> = Vec::new();
        let out = ask_selection_impl(
            &db,
            &LlmSettings::default(),
            unit_id,
            "选中的原文句子",
            "这句话什么意思？",
            &mut |d: &str| deltas.push(d.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(out, "mock 选段回答：这句话什么意思？");
        assert!(deltas.len() >= 2, "mock 选段回答应分多段推送");
        assert_eq!(deltas.concat(), out);

        assert!(ask_selection_impl(
            &db,
            &LlmSettings::default(),
            9999,
            "选",
            "问",
            &mut |_: &str| {}
        )
        .await
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn submit_answer_and_review_write_learning_log() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("log");
        let settings = LlmSettings::default();
        let today_str = scheduler::due_date(today(), 0);

        let questions = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        submit_answer_impl(&db, &settings, questions[0].id, "A")
            .await
            .unwrap();
        assert_eq!(db.count_log_on(&today_str, "answer").unwrap(), 1);
        assert_eq!(db.count_log_on(&today_str, "review").unwrap(), 0);

        let item_id = db
            .insert_review_item(unit_id, "要点甲", None, 2.5, 1, 0, "2026-10-01", "study")
            .unwrap();
        submit_review_impl(&db, item_id, true).unwrap();
        assert_eq!(db.count_log_on(&today_str, "review").unwrap(), 1);
        assert_eq!(db.count_log_on(&today_str, "answer").unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_plan_stats_and_streak() {
        let (db, dir, unit_id) = setup_unit("today-stats");
        db.insert_review_item(
            unit_id,
            "要点甲",
            None,
            2.5,
            1,
            0,
            &scheduler::due_date(today(), 0),
            "study",
        )
        .unwrap();

        // 无任何学习记录
        let plan = get_today_impl(&db).unwrap();
        assert_eq!(plan.due_reviews.len(), 1);
        assert_eq!(plan.reviewed_today, 0);
        assert_eq!(plan.due_total, 1);
        assert_eq!(plan.streak_days, 0);

        // 今天没记录、昨天有 → streak >= 1；再前一天也有 → 2；前天之前空一天 → 断档
        let d = |n: i64| scheduler::due_date(today() - Duration::days(n), 0);
        db.insert_log(&d(1), "review").unwrap();
        db.insert_log(&d(2), "answer").unwrap();
        db.insert_log(&d(4), "review").unwrap();

        let plan = get_today_impl(&db).unwrap();
        assert_eq!(plan.streak_days, 2, "昨天+前天连续，大前天空档");

        // 今天复习一次：reviewed_today=1、due_total=2、streak 接上今天变 3
        db.insert_log(&scheduler::due_date(today(), 0), "review")
            .unwrap();
        let plan = get_today_impl(&db).unwrap();
        assert_eq!(plan.reviewed_today, 1);
        assert_eq!(plan.due_total, 2);
        assert_eq!(plan.streak_days, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_wrong_questions_end_to_end() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, unit_id) = setup_unit("wrong-questions");
        let settings = LlmSettings::default();
        let book_id = db.get_unit(unit_id).unwrap().unwrap().book_id;

        let questions = generate_quiz_impl(&db, &settings, unit_id).await.unwrap();
        let mcq: Vec<&QuizQuestion> = questions.iter().filter(|q| q.qtype == QType::Mcq).collect();
        // 第二道单选题正确答案是 B，答 A → 错
        submit_answer_impl(&db, &settings, mcq[1].id, "A")
            .await
            .unwrap();

        let wrongs = list_wrong_questions_impl(&db, None, None).unwrap();
        assert_eq!(wrongs.len(), 1);
        assert_eq!(wrongs[0].question_id, mcq[1].id);
        assert_eq!(wrongs[0].wrong_count, 1);
        assert!(!wrongs[0].resolved);
        assert_eq!(wrongs[0].unit_title, "第一章");
        assert_eq!(wrongs[0].book_title, "测试书");
        // 序列化给前端的错题不包含答案
        let json = serde_json::to_string(&wrongs[0]).unwrap();
        assert!(!json.contains("answer"));
        assert!(!json.contains("explanation"));

        // 之后答对 → resolved 翻转，但仍在错题列表；过滤条件同时生效
        submit_answer_impl(&db, &settings, mcq[1].id, "B")
            .await
            .unwrap();
        let wrongs = list_wrong_questions_impl(&db, Some(book_id), Some(unit_id)).unwrap();
        assert_eq!(wrongs.len(), 1);
        assert!(wrongs[0].resolved);

        assert!(list_wrong_questions_impl(&db, Some(9999), None)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_question_impl_public_shape() {
        let (db, dir, unit_id) = setup_unit("get-question");
        let question_id = db
            .insert_question(
                unit_id,
                "mcq",
                "题干是什么？",
                &opts(&["A. 甲", "B. 乙", "C. 丙", "D. 丁"]),
                "A",
                "秘密解析",
                "要点甲",
            )
            .unwrap();

        let q = get_question_impl(&db, question_id).unwrap();
        assert_eq!(q.id, question_id);
        assert_eq!(q.unit_id, unit_id);
        assert_eq!(q.stem, "题干是什么？");
        assert_eq!(q.options.len(), 4);
        let json = serde_json::to_string(&q).unwrap();
        assert!(!json.contains("answer"));
        assert!(!json.contains("explanation"));
        assert!(!json.contains("秘密"));

        assert!(get_question_impl(&db, 9999).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unit_content_roundtrip() {
        let (db, dir, unit_id) = setup_unit("content");
        let uc = get_unit_content_impl(&db, unit_id).unwrap();
        assert_eq!(uc.book_title, "测试书");
        assert_eq!(uc.unit.id, unit_id);
        assert_eq!(uc.unit.status, UnitStatus::Unread);
        assert!(uc.content.contains("学习内容"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn book_detail_and_remove_book() {
        let dir = temp_dir("detail");
        let db = Db::open_in_memory().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/demo-book.md");
        let summary = ingest::import_book(&db, &dir, fixture.to_string_lossy().as_ref()).unwrap();

        let detail = get_book_detail_impl(&db, summary.id).unwrap();
        assert_eq!(detail.book.title, "demo-book");
        assert_eq!(detail.book.total_units, 3);
        assert_eq!(detail.units.len(), 3);
        assert!(detail.units[0].title.contains("第一章"));

        let book_dir = dir.join("books").join(summary.id.to_string());
        assert!(book_dir.exists());
        remove_book_impl(&db, &dir, summary.id).unwrap();
        assert!(!book_dir.exists());
        assert!(db.list_books().unwrap().is_empty());
        assert!(db.list_units(summary.id).unwrap().is_empty());
        assert!(get_book_detail_impl(&db, summary.id).is_err());
        // 重复删除幂等
        remove_book_impl(&db, &dir, summary.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_plan_due_and_next_units() {
        let (db, dir, unit_id) = setup_unit("today");
        // 第二本书：唯一单元已完成 → 不出现在 next_units
        let b2 = db
            .insert_book("书二", "/t/2.md", "md", "2026-10-06")
            .unwrap();
        let u2 = db.insert_unit(b2, 0, "唯一", "/t/2-0.txt").unwrap();
        db.update_unit_progress(u2, "done", Some(1.0)).unwrap();
        // 第三本书：没有任何单元 → 跳过
        db.insert_book("书三", "/t/3.md", "md", "2026-10-06")
            .unwrap();

        let yesterday = scheduler::due_date(today() - Duration::days(1), 0);
        db.insert_review_item(unit_id, "要点甲", None, 2.5, 1, 0, &yesterday, "study")
            .unwrap();
        let future = scheduler::due_date(today(), 10);
        db.insert_review_item(unit_id, "要点乙", None, 2.5, 1, 0, &future, "study")
            .unwrap();

        let plan = get_today_impl(&db).unwrap();
        assert_eq!(plan.due_reviews.len(), 1);
        assert_eq!(plan.due_reviews[0].knowledge_point, "要点甲");
        assert_eq!(plan.next_units.len(), 1);
        assert_eq!(plan.next_units[0].book_title, "测试书");
        assert_eq!(plan.next_units[0].unit.id, unit_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_task_and_sm2_progression() {
        let (db, dir, unit_id) = setup_unit("review");
        let question_id = db
            .insert_question(
                unit_id,
                "mcq",
                "题干是什么？",
                &opts(&["A. 甲", "B.乙", "C. 丙", "D. 丁"]),
                "A",
                "解析内容",
                "要点甲",
            )
            .unwrap();
        let item_id = db
            .insert_review_item(
                unit_id,
                "要点甲",
                Some(question_id),
                2.5,
                1,
                0,
                "2026-10-01",
                "wrong",
            )
            .unwrap();

        let task = start_review_impl(&db, item_id).unwrap();
        assert_eq!(task.item.knowledge_point, "要点甲");
        assert_eq!(task.item.unit_title, "第一章");
        assert_eq!(task.item.book_title, "测试书");
        let question = task.question.unwrap();
        assert_eq!(question.id, question_id);
        assert_eq!(question.options.len(), 4);
        let json = serde_json::to_string(&question).unwrap();
        assert!(!json.contains("answer"));

        assert!(start_review_impl(&db, 9999).is_err());

        submit_review_impl(&db, item_id, true).unwrap();
        let row = db.get_review_item(item_id).unwrap().unwrap();
        assert_eq!((row.reps, row.interval_days), (1, 1));
        assert_eq!(row.due_date, scheduler::due_date(today(), 1));

        submit_review_impl(&db, item_id, true).unwrap();
        let row = db.get_review_item(item_id).unwrap().unwrap();
        assert_eq!((row.reps, row.interval_days), (2, 2));

        submit_review_impl(&db, item_id, false).unwrap();
        let row = db.get_review_item(item_id).unwrap().unwrap();
        assert_eq!((row.reps, row.interval_days), (0, 1));
        assert!((row.ease - (2.5 + 0.02 + 0.02 - 0.32)).abs() < 1e-9);

        assert!(submit_review_impl(&db, 9999, true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_roundtrip_through_paths() {
        let dir = temp_dir("settings");
        save_settings_to(
            &dir,
            &LlmSettings {
                base_url: "https://api.example.com".to_string(),
                api_key: "sk-1".to_string(),
                model: "gpt".to_string(),
                auto_start_reading: false,
                disable_thinking: false,
                ..LlmSettings::default()
            },
        )
        .unwrap();
        let s = load_settings(&dir);
        assert_eq!(s.model, "gpt");
        assert_eq!(s.api_key, "sk-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resplit_in_continued_long_chapter_preserves_base_group_and_undo() {
        let (db, dir, uid) = setup_unit("continued-chapter");
        let original_book = db.get_unit(uid).unwrap().unwrap().book_id;
        remove_book_impl(&db, &dir, original_book).unwrap();
        let book = db
            .insert_book("续章书", "/tmp/continued-long.md", "md", "today")
            .unwrap();
        let mut ids = Vec::new();
        for index in 0..10 {
            let file = dir.join(format!("unit_{index}.txt"));
            std::fs::write(
                &file,
                "长章正文".repeat(if index == 0 { 10000 } else { 2000 }),
            )
            .unwrap();
            ids.push(
                db.insert_unit(
                    book,
                    index,
                    &format!("长章（{}）", index + 1),
                    file.to_str().unwrap(),
                )
                .unwrap(),
            );
        }
        let second = ids[1];
        resplit_unit_impl(&db, second, 1000).unwrap();
        assert_eq!(
            db.chapter_titles(book)
                .unwrap()
                .values()
                .collect::<std::collections::HashSet<_>>(),
            std::collections::HashSet::from([&"长章".to_string()])
        );
        assert_eq!(
            get_chapter_content_impl(&db, second).unwrap().chapter_title,
            "长章（续）"
        );
        db.undo_resplit(second).unwrap();
        assert_eq!(db.list_units(book).unwrap().len(), 10);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn learning_goal_reset_restarts_today_and_completion_keeps_quota_stable() {
        let (db, dir, first) = setup_unit("goal-reset-quota");
        let book = db.get_unit(first).unwrap().unwrap().book_id;
        db.set_learning_goal(book, 1, "2026-01-01T00:00:00+08:00")
            .unwrap();
        let restart = chrono::Local::now().to_rfc3339();
        db.set_learning_goal(book, 2, &restart).unwrap();
        assert_eq!(
            db.get_learning_goal(book).unwrap().unwrap().started_at,
            restart[..10]
        );
        for index in 1..14 {
            let file = dir.join(format!("unit_{index}.txt"));
            std::fs::write(&file, "正文").unwrap();
            db.insert_unit(
                book,
                index,
                &format!("第二章{index}"),
                file.to_str().unwrap(),
            )
            .unwrap();
        }
        let target = get_today_impl(&db).unwrap().goals[0].daily_target;
        db.update_unit_progress(first, "done", Some(1.0)).unwrap();
        db.record_unit_started(first, book, &scheduler::due_date(today(), 0))
            .unwrap();
        assert_eq!(get_today_impl(&db).unwrap().goals[0].daily_target, target);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_quiz_transaction_preserves_old_batch_and_terminal_progress() {
        let (db, dir, uid) = setup_unit("quiz-atomic-failure");
        let old = db
            .insert_question(
                uid,
                "mcq",
                "旧题",
                &opts(&["A. 甲", "B. 乙", "C. 丙", "D. 丁"]),
                "A",
                "解析",
                "旧知识",
            )
            .unwrap();
        db.update_unit_progress(uid, "done", Some(1.0)).unwrap();
        let drafts = vec![llm::QuizDraft {
            qtype: QType::Mcq,
            stem: "新题".into(),
            options: opts(&["A. 甲", "B. 乙", "C. 丙", "D. 丁"]),
            answer: "A".into(),
            explanation: "解".into(),
            knowledge_point: "新点".into(),
        }];
        assert!(db
            .insert_quiz_batch(uid, &drafts, "fault-after-new-quiz")
            .is_err());
        assert_eq!(
            db.list_questions(uid).unwrap().first().map(|q| q.id),
            Some(old)
        );
        let unit = db.get_unit(uid).unwrap().unwrap();
        assert_eq!((unit.status.as_str(), unit.mastery), ("done", Some(1.0)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcq_grading_variants() {
        let options = vec![
            "A. 苹果是水果".to_string(),
            "B. 香蕉是蔬菜".to_string(),
            "C. 梨是肉类".to_string(),
            "D. 桃是矿物".to_string(),
        ];
        assert!(grade_mcq("A", "A", &options));
        assert!(grade_mcq("a", "A", &options));
        assert!(grade_mcq(" A ", "A", &options));
        assert!(grade_mcq("A. 苹果是水果", "A", &options));
        assert!(grade_mcq("苹果是水果", "A", &options));
        assert!(grade_mcq("B. 香蕉是蔬菜", "B", &options));
        assert!(!grade_mcq("B", "A", &options));
        assert!(!grade_mcq("苹果是水果", "B", &options));
        assert!(!grade_mcq("", "A", &options));
        assert!(!grade_mcq("C. 梨是肉类", "A", &options));
        // 答案本身是完整选项文本时也能判
        assert!(grade_mcq("A", "苹果是水果", &options));
        assert!(grade_mcq("A. 苹果是水果", "苹果是水果", &options));
        assert!(!grade_mcq("B", "苹果是水果", &options));
    }

    #[test]
    fn missing_unit_or_question_errors() {
        let (db, dir, _unit_id) = setup_unit("missing");
        assert!(get_unit_content_impl(&db, 9999).is_err());
        assert!(get_book_detail_impl(&db, 9999).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 建一本两章三节的书：第一章（1）（2）+ 第二章，正文写到临时文件。
    fn setup_chapter_book(tag: &str) -> (Db, PathBuf, Vec<i64>) {
        let dir = temp_dir(tag);
        let db = Db::open_in_memory().unwrap();
        let book_id = db
            .insert_book("章书", "/tmp/章书.md", "md", "2026-10-09")
            .unwrap();
        let specs = [
            ("第一章（1）", "第一章第一节的正文内容。"),
            ("第一章（2）", "第一章第二节的正文内容。"),
            ("第二章", "第二章的全部正文内容。"),
        ];
        let mut ids = Vec::new();
        for (idx, (title, body)) in specs.iter().enumerate() {
            let file = dir.join(format!("unit_{idx}.txt"));
            std::fs::write(&file, body.repeat(80)).unwrap();
            let id = db
                .insert_unit(book_id, idx as i64, title, file.to_string_lossy().as_ref())
                .unwrap();
            ids.push(id);
        }
        (db, dir, ids)
    }

    #[test]
    fn chapter_content_groups_units_and_navigates() {
        let (db, dir, ids) = setup_chapter_book("chapter-content");

        let ch1 = get_chapter_content_impl(&db, ids[0]).unwrap();
        assert_eq!(ch1.book_title, "章书");
        assert_eq!(ch1.chapter_title, "第一章");
        assert_eq!((ch1.chapter_number, ch1.chapter_count), (1, 2));
        assert_eq!(ch1.segments.len(), 2);
        assert!(ch1.segments[0].content.contains("第一节"));
        assert!(ch1.segments[1].content.contains("第二节"));
        assert_eq!(ch1.prev_chapter_unit_id, None);
        assert_eq!(ch1.next_chapter_unit_id, Some(ids[2]));
        assert!(ch1.images_dir.is_none(), "无插图的书应为 None");

        // 章内任一小节都定位到同一章
        let same = get_chapter_content_impl(&db, ids[1]).unwrap();
        assert_eq!(same.chapter_number, 1);
        assert_eq!(same.next_chapter_unit_id, Some(ids[2]));

        let ch2 = get_chapter_content_impl(&db, ids[2]).unwrap();
        assert_eq!(ch2.chapter_title, "第二章");
        assert_eq!((ch2.chapter_number, ch2.chapter_count), (2, 2));
        assert_eq!(ch2.prev_chapter_unit_id, Some(ids[0]));
        assert_eq!(ch2.next_chapter_unit_id, None);

        assert!(get_chapter_content_impl(&db, 9999).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn book_detail_includes_chapter_groups() {
        let (db, dir, ids) = setup_chapter_book("detail-chapters");
        let book_id = db.get_unit(ids[0]).unwrap().unwrap().book_id;
        let detail = get_book_detail_impl(&db, book_id).unwrap();
        assert_eq!(detail.units.len(), 3);
        assert_eq!(detail.chapters.len(), 2);
        assert_eq!(detail.chapters[0].title, "第一章");
        assert_eq!(detail.chapters[0].first_unit_id, ids[0]);
        assert_eq!(detail.chapters[0].units.len(), 2);
        assert_eq!(detail.chapters[0].units[1].id, ids[1]);
        assert_eq!(detail.chapters[1].title, "第二章");
        assert_eq!(detail.chapters[1].units.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写一个带嵌套目录（第1章 > 1.1/1.2，第2章 独立）的最小 EPUB。
    fn write_nested_epub(dir: &Path) -> PathBuf {
        use std::io::Write;
        use zip::write::{SimpleFileOptions, ZipWriter};

        const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        const OPF: &str = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata><dc:title>层级书</dc:title></metadata>
  <manifest>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/s1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c3" href="text/s2.xhtml" media-type="application/xhtml+xml"/>
    <item id="c4" href="text/s3.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c1"/><itemref idref="c2"/><itemref idref="c3"/><itemref idref="c4"/>
  </spine>
</package>"#;
        const NCX: &str = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <docTitle><text>层级书</text></docTitle>
  <navMap>
    <navPoint id="n1"><navLabel><text>第1章 基础</text></navLabel><content src="text/ch1.xhtml"/>
      <navPoint id="n2"><navLabel><text>1.1 感知机</text></navLabel><content src="text/s1.xhtml"/></navPoint>
      <navPoint id="n3"><navLabel><text>1.2 回归</text></navLabel><content src="text/s2.xhtml"/></navPoint>
    </navPoint>
    <navPoint id="n4"><navLabel><text>第2章 硬件</text></navLabel><content src="text/s3.xhtml"/></navPoint>
  </navMap>
</ncx>"#;
        let page = |body: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>页</title></head><body><p>{body}</p></body></html>"#
            )
        };
        let files: Vec<(String, String)> = vec![
            ("META-INF/container.xml".into(), CONTAINER.into()),
            ("OEBPS/content.opf".into(), OPF.into()),
            ("OEBPS/toc.ncx".into(), NCX.into()),
            ("OEBPS/text/ch1.xhtml".into(), page("第1章引言。")),
            ("OEBPS/text/s1.xhtml".into(), page("感知机内容。")),
            ("OEBPS/text/s2.xhtml".into(), page("回归内容。")),
            ("OEBPS/text/s3.xhtml".into(), page("硬件内容。")),
        ];
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let options = SimpleFileOptions::default();
            for (name, content) in &files {
                writer.start_file(name, options).unwrap();
                writer.write_all(content.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        let path = dir.join("source.epub");
        std::fs::write(&path, buf.into_inner()).unwrap();
        path
    }

    #[test]
    fn chapter_grouping_uses_epub_toc_hierarchy() {
        let dir = temp_dir("epub-hier");
        let db = Db::open_in_memory().unwrap();
        let path = write_nested_epub(&dir);
        let summary = ingest::import_book(&db, &dir, path.to_string_lossy().as_ref()).unwrap();
        assert_eq!(summary.total_units, 4);

        let detail = get_book_detail_impl(&db, summary.id).unwrap();
        assert_eq!(detail.units.len(), 4);
        assert_eq!(detail.chapters.len(), 2);
        assert_eq!(detail.chapters[0].title, "第1章 基础");
        assert_eq!(detail.chapters[0].units.len(), 3);
        assert_eq!(detail.chapters[1].title, "第2章 硬件");
        assert_eq!(detail.chapters[1].units.len(), 1);

        // 从 1.2 小节进入：定位到整个第1章，下一章指向第2章首节
        let sec2 = detail.units[2].id;
        let ch = get_chapter_content_impl(&db, sec2).unwrap();
        assert_eq!(ch.chapter_title, "第1章 基础");
        assert_eq!(ch.segments.len(), 3);
        assert_eq!(ch.prev_chapter_unit_id, None);
        assert_eq!(ch.next_chapter_unit_id, Some(detail.units[3].id));

        // 源文件被移走 → 导入时已把源文件拷进 books/<id>/，source_path 指向副本，
        // 章划分不受影响（自包含，重装/换机后仍可精确切章）
        std::fs::remove_file(&path).unwrap();
        let detail2 = get_book_detail_impl(&db, summary.id).unwrap();
        assert_eq!(detail2.chapters.len(), 2);
        assert!(dir
            .join("books")
            .join(summary.id.to_string())
            .join("source.epub")
            .exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_chapter_reading_registers_each_unit_idempotently() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, ids) = setup_chapter_book("chapter-reading");
        let settings = LlmSettings::default();

        let mut deltas: Vec<String> = Vec::new();
        let session = start_chapter_reading_impl(&db, &settings, ids[0], &mut |d: &str| {
            deltas.push(d.to_string());
        })
        .await
        .unwrap();
        assert_eq!(deltas.concat(), session.explanation);
        assert!(session.explanation.contains("本章脉络"));
        // 展示知识点 = 各小节知识点的去重并集（mock 每节产出相同 3 个）
        assert_eq!(session.knowledge_points.len(), 3);

        // 章内两小节都登记：状态 reading、复习项、摘要；下一章不受影响
        let tomorrow = scheduler::due_date(today(), 1);
        for uid in &ids[..2] {
            let u = db.get_unit(*uid).unwrap().unwrap();
            assert_eq!(u.status, "reading");
            assert!(db.has_review_items(*uid).unwrap());
            assert!(db.get_unit_summary(*uid).unwrap().is_some());
        }
        assert_eq!(db.list_due_reviews(&tomorrow).unwrap().len(), 6);
        assert_eq!(db.get_unit(ids[2]).unwrap().unwrap().status, "unread");

        // 再次领读同一章：不重复建复习项
        start_chapter_reading_impl(&db, &settings, ids[1], &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(db.list_due_reviews(&tomorrow).unwrap().len(), 6);

        // 讲解已持久化：重取章节内容直接拿到，无需重新生成
        let ch = get_chapter_content_impl(&db, ids[0]).unwrap();
        let saved = ch.saved_session.expect("领读后应保存讲解");
        assert!(saved.explanation.contains("本章脉络"));
        assert_eq!(saved.knowledge_points.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chapter_content_without_reading_has_no_saved_session() {
        let (db, dir, ids) = setup_chapter_book("no-saved");
        let ch = get_chapter_content_impl(&db, ids[0]).unwrap();
        assert!(ch.saved_session.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chapter_content_strips_thinking_from_saved_explanation() {
        let (db, dir, ids) = setup_chapter_book("saved-thinking");
        db.upsert_chapter_explanation(
            ids[0],
            "用户要求我通读整章……</think>## 背景引入\n正文",
            &["知识点".to_string()],
            "2026-10-09 10:00:00",
        )
        .unwrap();
        let ch = get_chapter_content_impl(&db, ids[0]).unwrap();
        let saved = ch.saved_session.expect("应有讲解");
        assert_eq!(saved.explanation, "## 背景引入\n正文");
        assert_eq!(saved.knowledge_points, vec!["知识点".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chapter_content_drops_saved_explanation_that_is_only_thinking() {
        let (db, dir, ids) = setup_chapter_book("saved-only-thinking");
        db.upsert_chapter_explanation(
            ids[0],
            "用户要求我通读整章……</think>",
            &[],
            "2026-10-09 10:00:00",
        )
        .unwrap();
        let ch = get_chapter_content_impl(&db, ids[0]).unwrap();
        assert!(ch.saved_session.is_none(), "只剩思考时应视为未领读");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prev_context_strips_thinking_from_saved_summary() {
        let (db, dir, ids) = setup_chapter_book("summary-thinking");
        db.upsert_unit_summary(
            ids[0],
            "思考过程……</think>本单元摘要",
            "2026-10-09 10:00:00",
        )
        .unwrap();
        let unit = db.get_unit(ids[1]).unwrap().unwrap();
        let ctx = prev_context(&db, &unit).unwrap();
        assert_eq!(ctx, "《第一章（1）》：本单元摘要");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_chapter_reading_keeps_done_unit_status() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, ids) = setup_chapter_book("chapter-done");
        db.update_unit_progress(ids[0], "done", Some(0.8)).unwrap();
        // 从章内第二节领读整章：已完成的节不回退状态
        start_chapter_reading_impl(&db, &LlmSettings::default(), ids[1], &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(db.get_unit(ids[0]).unwrap().unwrap().status, "done");
        assert_eq!(db.get_unit(ids[1]).unwrap().unwrap().status, "reading");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ask_chapter_and_selection_stream_mock_answers() {
        std::env::set_var("AI_TEACHER_MOCK_LLM", "1");
        let (db, dir, ids) = setup_chapter_book("chapter-ask");
        let settings = LlmSettings::default();

        let mut deltas: Vec<String> = Vec::new();
        let out = ask_chapter_impl(
            &db,
            &settings,
            ids[0],
            "这章讲了什么？",
            &mut |d: &str| {
                deltas.push(d.to_string());
            },
        )
        .await
        .unwrap();
        assert_eq!(out, "mock 回答：这章讲了什么？");
        assert_eq!(deltas.concat(), out);

        let out = ask_chapter_selection_impl(
            &db,
            &settings,
            ids[1],
            "选中的一段原文",
            "什么意思？",
            None,
            &mut |_: &str| {},
        )
        .await
        .unwrap();
        assert_eq!(out, "mock 选段回答：什么意思？");

        assert!(
            ask_chapter_impl(&db, &settings, 9999, "问", &mut |_: &str| {})
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
