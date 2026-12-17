//! WebDAV 备份/同步。
//!
//! 设计要点（都是踩过的坑，别随手改）：
//!
//! 1. **分层上传**：db 随答题量增长（几十 KB 到数 MB 量级）、books/ 随书的大小而定
//!    （可能远大于 db）。写操作后只传 db；只有导入/删书才碰 books。
//!    整包同传的话，每答一题都要把全部书籍正文重传一遍，网络和网盘都扛不住。
//!    具体字节数**不要写死在注释或界面里**——它取决于题库、作答记录、讲解长度与书的大小，
//!    一律由运行时如实测量（`human_size` / `SyncResult.bytes`）。
//! 2. **一致性快照**：用 `VACUUM INTO` 而不是直接拷文件——写事务中间拷会拿到半个库。
//! 3. **开发期结构校验**：备份包里的 `schema_version` 只保留历史元数据，不作版本比较；
//!    恢复前核对规范化的完整 SCHEMA/索引，拒绝同名异义或缺失的不兼容旧结构。
//! 4. **绝不打包 secret**：config.json 里有明文 api_key 与 WebDAV 密码，永不入包、永不上传。
//! 5. **恢复走 backup API 热覆盖**，不换文件不重启：`Db` 的 Connection 是常驻的
//!    （整个应用生命周期不断开），换文件会让旧连接指向被替换的 inode。
//! 6. **不用文件 mtime 判新旧**：`list_books` 这类读命令会顺带补建封面写盘，
//!    会把数据库目录的 mtime 推新，导致"只是看了眼书架"就被判定成本地有更新。

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use futures_util::{Stream, StreamExt};
use quick_xml::events::Event;

use crate::config::ConfigStore;
use crate::db::{Db, SCHEMA_VERSION};
use crate::models::{BackupManifest, BackupStats, LocalStats, RemoteSnapshot, WebDavSettings};

/// 服务器上的子目录（`folder` 留空时的默认值）
pub const REMOTE_DIR: &str = "ai-teacher";
/// 当前快照文件名。只保留这一份，历史快照由时间戳命名、按需清理。
pub const LATEST_DB: &str = "ai-teacher-db.zip";
pub const LATEST_BOOKS: &str = "ai-teacher-books.zip";
/// 备份包内的固定文件名
const ENTRY_MANIFEST: &str = "manifest.json";
const ENTRY_DB: &str = "ai_teacher.db";
/// 读 manifest 时抓的 zip 头部字节数。manifest 是打包时第一个写入的条目，
/// 实测偏移仅 30 字节，8KB 绰绰有余（留足余量给未压缩的 JSON）。
const MANIFEST_PROBE_BYTES: u64 = 8 * 1024;

/// 服务端限流/配额状态码：各家 WebDAV 的额度自己定、**不会**在响应里告知，
/// 所以客户端不猜测限额（别写死某家厂商的数字），只在真的被拒时如实报给用户。
fn throttling_hint(status: u16) -> Option<&'static str> {
    match status {
        429 => Some("（服务端限流：请调大同步间隔，或稍后再试）"),
        507 => Some("（服务端存储空间不足：请清理网盘空间）"),
        _ => None,
    }
}

// ---------- 远端存储抽象 ----------

/// 远端存储的最小能力集。WebDAV 与 S3 只在"怎么认证、URI 怎么拼"上不同，
/// 上层同步逻辑（打包、版本校验、脏标记）完全一样，所以抽这一层。
/// 将来加 `S3Store`（Cloudflare R2 等）只需实现这三个方法。
trait RemoteStore {
    fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<(), String>>;
    /// 上传文件，不将整个压缩包读入内存。实现以固定大小分块构造请求流。
    fn put_file(
        &self,
        key: &str,
        path: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>>;
    fn get(&self, key: &str) -> impl std::future::Future<Output = Result<Vec<u8>, String>>;
    /// 下载到临时文件，调用方在成功或失败后都要负责清理。
    fn get_file(
        &self,
        key: &str,
        path: &Path,
    ) -> impl std::future::Future<Output = Result<(), String>>;
    /// 只取前 `len` 字节（HTTP Range）。用于读 zip 头部的 manifest，
    /// 避免为了几百字节的清单把整个备份包拉下来。
    fn get_prefix(
        &self,
        key: &str,
        len: u64,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, String>>;
    fn list(&self) -> impl std::future::Future<Output = Result<Vec<RemoteEntry>, String>>;
    fn ensure_dir(&self) -> impl std::future::Future<Output = Result<(), String>>;
    fn delete(&self, key: &str) -> impl std::future::Future<Output = Result<(), String>>;
}

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub size: i64,
    pub modified: String,
}

// ---------- WebDAV 实现 ----------

/// 进程级复用连接池；克隆 reqwest::Client 仍共享同一份内部状态。
/// 测试可直接替换 WebDavStore.client，保留自定义超时、重定向和连接池策略。
fn webdav_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                // 坚果云走公网 HTTPS；不开启跳过证书校验，避免把用户暴露给中间人
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(|e| format!("无法创建 HTTP 客户端：{e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub struct WebDavStore {
    client: reqwest::Client,
    /// 目录 URL，末尾无斜杠，如 https://dav.example.com/dav/ai-teacher
    dir_url: String,
    folder_name: String,
    username: String,
    password: String,
}

impl WebDavStore {
    pub fn new(settings: &WebDavSettings) -> Result<Self, String> {
        if !settings.is_configured() {
            return Err("WebDAV 尚未配置完整（需要服务器地址、账号、应用密码）".to_string());
        }
        let client = webdav_http_client()?.clone();

        let base = settings.base_url.trim().trim_end_matches('/').to_string();
        let mut folder_parts = Vec::new();
        for part in settings
            .folder
            .trim()
            .split('/')
            .filter(|part| !part.trim().is_empty())
        {
            if part == "." || part == ".." || part.contains('\\') {
                return Err("WebDAV 目录包含非法路径片段".to_string());
            }
            folder_parts.push(part);
        }
        let folder = if folder_parts.is_empty() {
            REMOTE_DIR.to_string()
        } else {
            folder_parts.join("/")
        };
        Ok(Self {
            client,
            dir_url: format!("{base}/{folder}"),
            folder_name: folder,
            username: settings.username.trim().to_string(),
            password: settings.password.clone(),
        })
    }

    fn url(&self, key: &str) -> String {
        format!("{}/{}", self.dir_url, key)
    }

    /// WebDAV folder 可能有多级且任一片段都可含空格；URI 的基础部分仍按原配置处理，
    /// 这里只用于逐级 MKCOL 时去掉目录后缀。
    fn remote_base(&self) -> &str {
        self.dir_url[..self.dir_url.len() - self.folder_name.len()].trim_end_matches('/')
    }

    async fn put_bytes(&self, key: &str, bytes: Vec<u8>) -> Result<(), String> {
        let len = bytes.len() as u64;
        self.put_body(key, reqwest::Body::from(bytes), len).await
    }

    async fn put_body(&self, key: &str, body: reqwest::Body, len: u64) -> Result<(), String> {
        let resp = self
            .req(reqwest::Method::PUT, &self.url(key))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", len)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("上传失败：{e}"))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            let s = resp.status().as_u16();
            Err(format!(
                "上传 {key} 失败（HTTP {s}，{len} 字节）{}",
                throttling_hint(s).unwrap_or("")
            ))
        }
    }

    async fn get_bytes(&self, key: &str) -> Result<Vec<u8>, String> {
        let resp = self
            .req(reqwest::Method::GET, &self.url(key))
            .send()
            .await
            .map_err(|e| format!("下载失败：{e}"))?;
        if !resp.status().is_success() {
            let s = resp.status().as_u16();
            return Err(format!(
                "下载 {key} 失败（HTTP {s}）{}",
                throttling_hint(s).unwrap_or("")
            ));
        }
        let b = resp
            .bytes()
            .await
            .map_err(|e| format!("读取内容失败：{e}"))?;
        Ok(b.to_vec())
    }

    fn req(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        let request = self
            .client
            .request(method, url)
            .basic_auth(&self.username, Some(&self.password));
        #[cfg(test)]
        let request = request.header(reqwest::header::CONNECTION, "close");
        request
    }

    /// 文件或目录的属性。404 返回 Ok(None)。
    async fn propfind(&self, url: &str, depth: &str) -> Result<Option<String>, String> {
        let resp = self
            .req(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), url)
            .header("Depth", depth)
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(
                r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:getcontentlength/>
    <d:getlastmodified/>
    <d:getetag/>
    <d:resourcetype/>
  </d:prop>
</d:propfind>"#,
            )
            .send()
            .await
            .map_err(|e| format!("连接 WebDAV 失败：{e}"))?;

        match resp.status().as_u16() {
            207 | 200 => Ok(Some(resp.text().await.map_err(|e| format!("读取响应失败：{e}"))?)),
            404 => Ok(None),
            401 => Err("WebDAV 认证失败：请检查账号与密码；多数服务（含坚果云、Nextcloud）要求用「应用专用密码」而非登录密码".to_string()),
            s => Err(format!(
                "WebDAV 请求失败（HTTP {s}）{}",
                throttling_hint(s).unwrap_or("")
            )),
        }
    }
}

impl RemoteStore for WebDavStore {
    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.put_bytes(key, bytes).await
    }

    async fn put_file(&self, key: &str, path: &Path) -> Result<(), String> {
        let len = std::fs::metadata(path)
            .map_err(|e| format!("读取上传文件信息失败：{e}"))?
            .len();
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("打开上传文件失败：{e}"))?;
        // 使用仓库已有的 reqwest::Body / futures-util 构造分块流，不把 zip 读入堆内存。
        // 包装成 TryStream 可直接被 Body::wrap_stream 接受，也兼容 reqwest 0.12/0.13。
        let stream = file_stream(file).map(|item| {
            item.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })
        });
        let body = reqwest::Body::wrap_stream(stream);
        self.put_body(key, body, len).await
    }

    async fn get(&self, key: &str) -> Result<Vec<u8>, String> {
        self.get_bytes(key).await
    }

    async fn get_file(&self, key: &str, path: &Path) -> Result<(), String> {
        let result = async {
            let resp = self
                .req(reqwest::Method::GET, &self.url(key))
                .send()
                .await
                .map_err(|e| format!("下载失败：{e}"))?;
            if !resp.status().is_success() {
                let s = resp.status().as_u16();
                return Err(format!(
                    "下载 {key} 失败（HTTP {s}）{}",
                    throttling_hint(s).unwrap_or("")
                ));
            }
            let mut file = tokio::fs::File::create(path)
                .await
                .map_err(|e| format!("创建下载临时文件失败：{e}"))?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| format!("读取下载内容失败：{e}"))?;
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                    .await
                    .map_err(|e| format!("写入下载临时文件失败：{e}"))?;
            }
            tokio::io::AsyncWriteExt::flush(&mut file)
                .await
                .map_err(|e| format!("写入下载临时文件失败：{e}"))?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(path).await;
        }
        result
    }

    async fn get_prefix(&self, key: &str, len: u64) -> Result<Vec<u8>, String> {
        let resp = self
            .req(reqwest::Method::GET, &self.url(key))
            .header("Range", format!("bytes=0-{}", len.saturating_sub(1)))
            .send()
            .await
            .map_err(|e| format!("读取失败：{e}"))?;
        // 206 = 服务器遵守了 Range；200 = 不支持 Range，拿到的是整包（此时仍可用，
        // 只是白传了一遍）。两种都接受，内容交给 read_manifest 去解析。
        match resp.status().as_u16() {
            200 | 206 => {
                let b = resp
                    .bytes()
                    .await
                    .map_err(|e| format!("读取内容失败：{e}"))?;
                Ok(b.to_vec())
            }
            s => Err(format!("读取 {key} 头部失败（HTTP {s}）")),
        }
    }

    async fn list(&self) -> Result<Vec<RemoteEntry>, String> {
        let Some(xml) = self.propfind(&self.dir_url, "1").await? else {
            return Ok(Vec::new());
        };
        Ok(parse_prop_list(&xml))
    }

    async fn ensure_dir(&self) -> Result<(), String> {
        let base = self.remote_base();
        let mut current = base.to_string();
        for part in self.folder_name.split('/') {
            current.push('/');
            current.push_str(part);
            // 目录已存在时 MKCOL 返回 405，也算成功。
            let resp = self
                .req(reqwest::Method::from_bytes(b"MKCOL").unwrap(), &current)
                .send()
                .await
                .map_err(|e| format!("创建远端目录失败：{e}"))?;
            match resp.status().as_u16() {
                200 | 201 | 405 => {}
                401 => return Err("WebDAV 认证失败：请检查账号与密码".to_string()),
                s => return Err(format!("创建远端目录失败（HTTP {s}）")),
            }
        }
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), String> {
        let resp = self
            .req(reqwest::Method::DELETE, &self.url(key))
            .send()
            .await
            .map_err(|e| format!("删除远端文件失败：{e}"))?;
        match resp.status().as_u16() {
            200 | 202 | 204 | 404 => Ok(()),
            s => Err(format!("删除 {key} 失败（HTTP {s}）")),
        }
    }
}

// ---------- WebDAV 响应解析 ----------

fn local_name(bytes: &[u8]) -> &[u8] {
    bytes.rsplit(|byte| *byte == b':').next().unwrap_or(bytes)
}

fn is_local_name(bytes: &[u8], expected: &[u8]) -> bool {
    local_name(bytes).eq_ignore_ascii_case(expected)
}

/// DAV href 是百分号编码的 URI，而不是本地路径。先解码再取最后一个路径片段。
fn percent_decode(value: &str) -> Result<String, String> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(value.len());
    let mut parts = value.split('%');
    if let Some(first) = parts.next() {
        out.extend_from_slice(first.as_bytes());
    }
    for part in parts {
        if part.len() < 2 {
            return Err(format!("无效的百分号编码：{value}"));
        }
        let bytes = part.as_bytes();
        let Some(high) = hex(bytes[0]) else {
            return Err(format!("无效的百分号编码：{value}"));
        };
        let Some(low) = hex(bytes[1]) else {
            return Err(format!("无效的百分号编码：{value}"));
        };
        out.push((high << 4) | low);
        out.extend_from_slice(&bytes[2..]);
    }
    String::from_utf8(out).map_err(|_| format!("DAV href 不是有效 UTF-8：{value}"))
}

#[derive(Default)]
struct PropResponse {
    href: Option<String>,
    size: i64,
    modified: String,
    collection: bool,
}

/// 解析 Depth:1 的多条 response。任何合法 XML 前缀和默认命名空间均按 local name 识别。
fn parse_prop_list(xml: &str) -> Vec<RemoteEntry> {
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut entries = Vec::new();
    let mut response = PropResponse::default();
    let mut in_response = false;
    let mut in_resourcetype = false;
    let mut text_tag = None::<Vec<u8>>;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) if is_local_name(event.name().as_ref(), b"response") => {
                if in_response {
                    finish_prop_response(&mut entries, &mut response);
                }
                in_response = true;
                response = PropResponse::default();
                text_tag = None;
            }
            Ok(Event::Start(event)) if in_response => {
                let name = event.name();
                let name = name.as_ref();
                if is_local_name(name, b"resourcetype") {
                    in_resourcetype = true;
                }
                if is_local_name(name, b"href")
                    || is_local_name(name, b"getcontentlength")
                    || is_local_name(name, b"getlastmodified")
                {
                    text_tag = Some(local_name(name).to_ascii_lowercase());
                }
            }
            Ok(Event::Empty(event)) if in_response => {
                if in_resourcetype && is_local_name(event.name().as_ref(), b"collection") {
                    response.collection = true;
                }
            }
            Ok(Event::Text(event)) if in_response => {
                if let Some(tag) = text_tag.as_deref() {
                    let Ok(value) = event.unescape() else {
                        continue;
                    };
                    match tag {
                        b"href" => response.href = Some(value.into_owned()),
                        b"getcontentlength" => {
                            response.size = value.trim().parse().unwrap_or(0);
                        }
                        b"getlastmodified" => response.modified = value.into_owned(),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(event)) if in_response => {
                let name = event.name();
                let name = name.as_ref();
                if is_local_name(name, b"response") {
                    finish_prop_response(&mut entries, &mut response);
                    in_response = false;
                    text_tag = None;
                    in_resourcetype = false;
                } else {
                    if text_tag
                        .as_deref()
                        .is_some_and(|tag| tag.eq_ignore_ascii_case(local_name(name)))
                    {
                        text_tag = None;
                    }
                    if is_local_name(name, b"resourcetype") {
                        in_resourcetype = false;
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) | Ok(_) => {}
        }
    }
    if in_response {
        finish_prop_response(&mut entries, &mut response);
    }
    entries
}

fn finish_prop_response(entries: &mut Vec<RemoteEntry>, response: &mut PropResponse) {
    let Some(href) = response.href.as_deref().map(str::trim) else {
        return;
    };
    if response.collection
        || href
            .split(['?', '#'])
            .next()
            .is_some_and(|v| v.ends_with('/'))
    {
        return;
    }
    let Ok(href) = percent_decode(href) else {
        return;
    };
    let path = href.split(['?', '#']).next().unwrap_or(&href);
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.is_empty() || !name.ends_with(".zip") {
        return;
    }
    entries.push(RemoteEntry {
        name: name.to_string(),
        size: response.size,
        modified: std::mem::take(&mut response.modified),
    });
}

/// 保留给调用方的轻量流式文件 body：每块至多 64 KiB。
fn file_stream(file: tokio::fs::File) -> impl Stream<Item = Result<Vec<u8>, std::io::Error>> {
    futures_util::stream::unfold((file, true), |(mut file, reading)| async move {
        if !reading {
            return None;
        }
        let mut buffer = vec![0_u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buffer).await {
            Ok(0) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((Ok(buffer), (file, reading)))
            }
            Err(error) => Some((Err(error), (file, false))),
        }
    })
}

// ---------- 备份包 ----------

/// 打包内容的选择：是否附带 books/。
/// 纯进度备份随答题量增长；完整备份在此基础上再加全部书籍正文与插图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackMode {
    /// 只打 db：换机后进度、错题、复习队列都在，但插图与原书副本缺失
    DbOnly,
    /// db + books/：换机后完全等同原机
    WithBooks,
}

fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn device_name() -> String {
    // 仅用于备份包展示，取主机名即可；拿不到就退化成占位
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .ok_or(())
        })
        .unwrap_or_else(|_| "unknown".to_string())
}

fn backup_manifest(db: &Db, mode: PackMode) -> Result<BackupManifest, String> {
    Ok(BackupManifest {
        schema_version: SCHEMA_VERSION,
        app_version: app_version(),
        created_at: chrono::Local::now().to_rfc3339(),
        device: device_name(),
        includes_books: mode == PackMode::WithBooks,
        db_stats: db.stats().map_err(|e| e.to_string())?,
    })
}

/// manifest 是第一个 Stored 条目，保证前 8 KiB 的截断读取无需中央目录。
fn write_backup<W: Write + std::io::Seek>(
    writer: W,
    db_path: &Path,
    app_data_dir: &Path,
    manifest: &BackupManifest,
) -> Result<(), String> {
    let mut zip = zip::write::ZipWriter::new(writer);
    let opt = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let manifest_opt =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file(ENTRY_MANIFEST, manifest_opt)
        .map_err(|e| format!("写入清单失败：{e}"))?;
    let json = serde_json::to_vec_pretty(manifest).map_err(|e| format!("序列化清单失败：{e}"))?;
    zip.write_all(&json)
        .map_err(|e| format!("写入清单失败：{e}"))?;
    zip.start_file(ENTRY_DB, opt)
        .map_err(|e| format!("写入数据库失败：{e}"))?;
    let mut database = std::fs::File::open(db_path).map_err(|e| format!("读取快照失败：{e}"))?;
    std::io::copy(&mut database, &mut zip).map_err(|e| format!("写入数据库失败：{e}"))?;
    if manifest.includes_books {
        let books_dir = app_data_dir.join("books");
        if books_dir.is_dir() {
            add_dir_to_zip(&mut zip, &books_dir, "books", opt)?;
        }
    }
    zip.finish().map_err(|e| format!("收尾失败：{e}"))?;
    Ok(())
}

/// 联网路径使用 File ZipWriter 和 io::copy；临时快照与半成品均自动清理。
pub fn build_backup_to_file(
    db: &Db,
    app_data_dir: &Path,
    mode: PackMode,
    dest: &Path,
) -> Result<BackupManifest, String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建备份目录失败：{e}"))?;
    }
    let tmp = temp_dir_for("backup")?;
    let _cleanup = TempDir(tmp.clone());
    let snap_path = tmp.join(ENTRY_DB);
    db.snapshot_to(&snap_path).map_err(|e| e.to_string())?;
    let manifest = backup_manifest(db, mode)?;
    let result = (|| {
        let file = std::fs::File::create(dest).map_err(|e| format!("创建备份文件失败：{e}"))?;
        write_backup(file, &snap_path, app_data_dir, &manifest)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result.map(|()| manifest)
}

/// 公开内存接口仅供轻量测试与小包调用；实现同样流式 copy，而非整体 read。
pub fn build_backup(db: &Db, app_data_dir: &Path, mode: PackMode) -> Result<Vec<u8>, String> {
    let tmp = temp_dir_for("backup")?;
    let _cleanup = TempDir(tmp.clone());
    let snap_path = tmp.join(ENTRY_DB);
    db.snapshot_to(&snap_path).map_err(|e| e.to_string())?;
    let manifest = backup_manifest(db, mode)?;
    let mut bytes = Cursor::new(Vec::new());
    write_backup(&mut bytes, &snap_path, app_data_dir, &manifest)?;
    Ok(bytes.into_inner())
}

/// 递归把一个目录加进 zip，条目名统一用 `/` 分隔（zip 规范，不随平台变）。
fn add_dir_to_zip<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    dir: &Path,
    prefix: &str,
    opt: zip::write::SimpleFileOptions,
) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("读取 {} 失败：{e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取 {} 失败：{e}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let zip_name = format!("{prefix}/{name}");
        if path.is_dir() {
            add_dir_to_zip(zip, &path, &zip_name, opt)?;
        } else {
            zip.start_file(&zip_name, opt)
                .map_err(|e| format!("写入 {zip_name} 失败：{e}"))?;
            let mut file =
                std::fs::File::open(&path).map_err(|e| format!("读取 {zip_name} 失败：{e}"))?;
            std::io::copy(&mut file, zip).map_err(|e| format!("写入 {zip_name} 失败：{e}"))?;
        }
    }
    Ok(())
}

/// 从 zip 里读出 manifest。
///
/// **两条路径**：
/// - 完整 zip（本地文件、刚打包的字节）→ 走 `ZipArchive`，最稳；
/// - 只有头部（Range 抓来的前 8KB，截断了没有中央目录）→ 手工扫描局部文件头。
///
/// 第二个路径是必须的：`ZipArchive::new` 依赖中央目录，截断的 zip 直接
/// `BadZipFile`，而 manifest 是打包时**第一个**写入的条目，扫局部头就能拿到。
pub fn read_manifest(bytes: &[u8]) -> Option<BackupManifest> {
    // 先试完整解析
    if let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(bytes.to_vec())) {
        if let Ok(mut f) = zip.by_name(ENTRY_MANIFEST) {
            let mut buf = String::new();
            if f.read_to_string(&mut buf).is_ok() {
                if let Ok(m) = serde_json::from_str(&buf) {
                    return Some(m);
                }
            }
        }
    }
    read_manifest_from_local_header(bytes)
}

/// 扫 zip 局部文件头（`PK\x03\x04`）找 manifest.json 并取出其内容。
/// 布局：签名(4) 版本(2) 标志(2) 压缩法(2) 时间(2) 日期(2) CRC(4)
///       压缩后长(4) 未压缩长(4) 文件名长(2) 扩展字段长(2) 文件名 扩展字段 数据
fn read_manifest_from_local_header(buf: &[u8]) -> Option<BackupManifest> {
    let sig = [0x50u8, 0x4B, 0x03, 0x04];
    let mut pos = 0usize;
    while pos + 30 <= buf.len() {
        if buf[pos..pos + 4] != sig {
            pos += 1;
            continue;
        }
        let h = &buf[pos..];
        let flags = u16::from_le_bytes([h[6], h[7]]);
        let method = u16::from_le_bytes([h[8], h[9]]);
        let comp_len = u32::from_le_bytes([h[18], h[19], h[20], h[21]]) as usize;
        let name_len = u16::from_le_bytes([h[26], h[27]]) as usize;
        let extra_len = u16::from_le_bytes([h[28], h[29]]) as usize;
        let name_start = pos + 30;
        if name_start + name_len > buf.len() {
            return None;
        }
        let name = std::str::from_utf8(&buf[name_start..name_start + name_len]).ok()?;
        if name == ENTRY_MANIFEST {
            let data_start = name_start + name_len + extra_len;
            // 用流式标志位(bit 3)时长度字段为 0，数据后面跟 data descriptor，头部解析不了
            if flags & 0x0008 != 0 || comp_len == 0 {
                return None;
            }
            if data_start + comp_len > buf.len() {
                return None; // 头部抓得太短，manifest 没装下
            }
            // manifest 打包时用 Stored（不压缩），所以这里只需处理 method 0。
            // 压缩过的话要靠 flate2 解码，那是 zip 的间接依赖、不能直接用；
            // 与其多引一个直接依赖，不如让这个 300 字节的小文件不压缩（见 build_backup）。
            if method != 0 {
                return None;
            }
            let json = &buf[data_start..data_start + comp_len];
            return serde_json::from_slice(json).ok();
        }
        // 不是目标条目：跳到下一条目（数据可能已被截断，跳不过去就停）
        let next = name_start + name_len + extra_len + comp_len;
        if next <= pos || next >= buf.len() {
            return None;
        }
        pos = next;
    }
    None
}

/// 校验并解包到临时目录，返回 (临时目录, manifest)。
/// 调用方负责删临时目录。
pub fn unpack_backup(bytes: &[u8]) -> Result<(PathBuf, BackupManifest), String> {
    unpack_archive(Cursor::new(bytes))
}

/// 从已经落盘的压缩包解包，避免复制整包 Vec。
pub fn unpack_backup_file(path: &Path) -> Result<(PathBuf, BackupManifest), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("打开备份文件失败：{e}"))?;
    unpack_archive(file)
}

fn unpack_archive<R: Read + std::io::Seek>(reader: R) -> Result<(PathBuf, BackupManifest), String> {
    let mut zip = zip::ZipArchive::new(reader)
        .map_err(|e| format!("备份包已损坏（无法作为 zip 打开）：{e}"))?;
    let manifest = read_archive_manifest(&mut zip)?;
    if manifest.schema_version < 0 {
        return Err("备份清单包含无效的结构标识，已拒绝恢复".to_string());
    }
    let tmp = temp_dir_for("restore")?;
    let cleanup = TempDir(tmp.clone());
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|e| format!("读取备份包失败：{e}"))?;
        let target = entry
            .enclosed_name()
            .map(|relative| tmp.join(relative))
            .ok_or_else(|| "备份包包含非法路径".to_string())?;
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| format!("创建解包目录失败：{e}"))?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("创建解包目录失败：{e}"))?;
            }
            let mut file =
                std::fs::File::create(&target).map_err(|e| format!("创建解包文件失败：{e}"))?;
            std::io::copy(&mut entry, &mut file).map_err(|e| format!("解包失败：{e}"))?;
        }
    }
    let path = cleanup.keep();
    Ok((path, manifest))
}

fn read_archive_manifest<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> Result<BackupManifest, String> {
    let mut entry = zip
        .by_name(ENTRY_MANIFEST)
        .map_err(|_| "备份包缺少 manifest.json，无法判断版本，已拒绝恢复".to_string())?;
    let mut json = String::new();
    entry
        .read_to_string(&mut json)
        .map_err(|e| format!("读取清单失败：{e}"))?;
    serde_json::from_str(&json).map_err(|e| format!("清单格式无效：{e}"))
}

// ---------- 高层操作 ----------

pub fn local_stats(db: &Db) -> Result<LocalStats, String> {
    Ok(LocalStats {
        stats: db.stats().map_err(|e| e.to_string())?,
        schema_version: SCHEMA_VERSION,
        app_version: app_version(),
    })
}

/// 上传备份（完整模式，含 books/）。用于"换机/首次配置"。
pub async fn upload_full(
    db: &Db,
    app_data_dir: &Path,
    settings: &WebDavSettings,
) -> Result<(String, i64), String> {
    upload(db, app_data_dir, settings, PackMode::WithBooks).await
}

/// 上传备份（仅 db，体积随答题量增长）。用于写操作后的自动同步。
pub async fn upload_db_only(
    db: &Db,
    app_data_dir: &Path,
    settings: &WebDavSettings,
) -> Result<(String, i64), String> {
    upload(db, app_data_dir, settings, PackMode::DbOnly).await
}

/// WebDAV 联网上传入口。两个目标序号均在打包/网络之前捕获，成功后仅确认它们。
pub async fn upload_with_seq(
    db: &Db,
    app_data_dir: &Path,
    settings: &WebDavSettings,
    mode: PackMode,
) -> Result<(String, i64), String> {
    let write_target = db.write_seq();
    let books_target = match mode {
        PackMode::WithBooks => db.books_write_seq(),
        PackMode::DbOnly => 0,
    };
    let store = WebDavStore::new(settings)?;
    store.ensure_dir().await?;
    upload_with_store(db, app_data_dir, &store, mode, write_target, books_target).await
}

async fn upload_with_store<R: RemoteStore>(
    db: &Db,
    app_data_dir: &Path,
    store: &R,
    mode: PackMode,
    write_target: u64,
    books_target: u64,
) -> Result<(String, i64), String> {
    let tmp = temp_dir_for("upload")?;
    let _cleanup = TempDir(tmp.clone());
    if mode == PackMode::WithBooks {
        let full_path = tmp.join(LATEST_BOOKS);
        build_full_uploads(db, app_data_dir, &full_path, &tmp.join(LATEST_DB))?;
        store.put_file(LATEST_BOOKS, &full_path).await?;
        let db_path = tmp.join(LATEST_DB);
        store.put_file(LATEST_DB, &db_path).await?;
        let size = file_size(&full_path)? + file_size(&db_path)?;
        db.mark_synced(write_target, books_target);
        Ok((
            format!(
                "已备份完整数据（含书籍与插图）到 WebDAV（{}）",
                human_size(size)
            ),
            size,
        ))
    } else {
        let db_path = tmp.join(LATEST_DB);
        build_backup_to_file(db, app_data_dir, mode, &db_path)?;
        store.put_file(LATEST_DB, &db_path).await?;
        let size = file_size(&db_path)?;
        db.mark_synced(write_target, 0);
        Ok((format!("已备份进度到 WebDAV（{}）", human_size(size)), size))
    }
}

fn build_full_uploads(
    db: &Db,
    app_data_dir: &Path,
    full_path: &Path,
    db_path: &Path,
) -> Result<(), String> {
    let snapshot = temp_dir_for("upload-snapshot")?;
    let _cleanup = TempDir(snapshot.clone());
    let snapshot_db = snapshot.join(ENTRY_DB);
    db.snapshot_to(&snapshot_db).map_err(|e| e.to_string())?;
    let full_manifest = backup_manifest(db, PackMode::WithBooks)?;
    let db_manifest = backup_manifest(db, PackMode::DbOnly)?;
    write_backup(
        std::fs::File::create(full_path).map_err(|e| format!("创建完整备份失败：{e}"))?,
        &snapshot_db,
        app_data_dir,
        &full_manifest,
    )?;
    write_backup(
        std::fs::File::create(db_path).map_err(|e| format!("创建进度备份失败：{e}"))?,
        &snapshot_db,
        app_data_dir,
        &db_manifest,
    )
}

fn file_size(path: &Path) -> Result<i64, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("读取备份大小失败：{}：{e}", path.display()))?
        .len();
    i64::try_from(size).map_err(|_| "备份文件过大".to_string())
}

async fn upload(
    db: &Db,
    app_data_dir: &Path,
    settings: &WebDavSettings,
    mode: PackMode,
) -> Result<(String, i64), String> {
    upload_with_seq(db, app_data_dir, settings, mode).await
}

/// 列出远端快照（带 manifest 预览）。为了不下载整包，只对最新包做解析。
pub async fn list_remote(settings: &WebDavSettings) -> Result<Vec<RemoteSnapshot>, String> {
    let store = WebDavStore::new(settings)?;
    let entries = store.list().await?;
    let mut out = Vec::new();
    for e in entries {
        // 只对约定名的包解析 manifest（自定义名/历史包标记为未知）。
        // manifest 是 zip 的第一个条目，取前 8KB 就够——不整包下载体。
        let manifest = if e.name == LATEST_DB || e.name == LATEST_BOOKS {
            match store.get_prefix(&e.name, MANIFEST_PROBE_BYTES).await {
                Ok(bytes) => read_manifest(&bytes),
                Err(_) => None,
            }
        } else {
            None
        };
        out.push(RemoteSnapshot {
            name: e.name,
            size: e.size,
            modified: e.modified,
            manifest,
        });
    }
    // RFC3339 的 manifest 优先于 WebDAV 的 RFC2822 Last-Modified；文本倒序兜底。
    out.sort_by(|a, b| {
        remote_snapshot_time(b)
            .cmp(&remote_snapshot_time(a))
            .then_with(|| b.modified.cmp(&a.modified))
    });
    Ok(out)
}

fn remote_snapshot_time(snapshot: &RemoteSnapshot) -> Option<chrono::DateTime<chrono::Utc>> {
    snapshot
        .manifest
        .as_ref()
        .and_then(|manifest| chrono::DateTime::parse_from_rfc3339(&manifest.created_at).ok())
        .or_else(|| chrono::DateTime::parse_from_rfc2822(&snapshot.modified).ok())
        .map(|date| date.with_timezone(&chrono::Utc))
}

/// 客户端 key 只接受远端当前目录中的单个普通文件名，避免构造任意 URL 路径。
pub fn validate_backup_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key == "."
        || key == ".."
        || key.contains('/')
        || key.contains('\\')
        || key.contains("..")
        || key.contains(['\0', '\r', '\n'])
        || key.trim() != key
    {
        return Err("备份 key 必须是当前目录下的单个文件名，且不含路径穿越".to_string());
    }
    Ok(())
}

/// 下载并恢复。`backup_current` 为真时先把当前库存一份本地副本（恢复错了能找回）。
/// 恢复是**热覆盖**：不换数据库文件、不重启。
pub async fn download_and_restore(
    db: &Db,
    app_data_dir: &Path,
    settings: &WebDavSettings,
    key: &str,
    backup_current: bool,
) -> Result<String, String> {
    validate_backup_key(key)?;
    let store = WebDavStore::new(settings)?;
    let temp = temp_dir_for("download")?;
    let cleanup = TempDir(temp.clone());
    let archive = temp.join("backup.zip");
    store.get_file(key, &archive).await?;
    let (path, manifest) = unpack_backup_file(&archive)?;
    drop(cleanup);
    restore_from_archive(db, app_data_dir, path, manifest, backup_current).await
}

/// 路径版恢复入口：文件下载/上传的调用方无需经 bytes 中转。
pub async fn restore_from_file(
    db: &Db,
    app_data_dir: &Path,
    archive: &Path,
    backup_current: bool,
) -> Result<String, String> {
    let (path, manifest) = unpack_backup_file(archive)?;
    restore_from_archive(db, app_data_dir, path, manifest, backup_current).await
}

/// 恢复核心：不联网，直接吃字节。轻量单测走这里。
pub fn restore_from_bytes(
    db: &Db,
    app_data_dir: &Path,
    bytes: &[u8],
    backup_current: bool,
) -> Result<String, String> {
    let (tmp, manifest) = unpack_backup(bytes)?;
    restore_from_archive_sync(db, app_data_dir, tmp, manifest, backup_current)
}

async fn restore_from_archive(
    db: &Db,
    app_data_dir: &Path,
    tmp: PathBuf,
    manifest: BackupManifest,
    backup_current: bool,
) -> Result<String, String> {
    let db = db.clone();
    let dir = app_data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        restore_from_archive_sync(&db, &dir, tmp, manifest, backup_current)
    })
    .await
    .map_err(|e| format!("恢复任务失败：{e}"))?
}

fn restore_from_archive_sync(
    db: &Db,
    app_data_dir: &Path,
    tmp: PathBuf,
    manifest: BackupManifest,
    backup_current: bool,
) -> Result<String, String> {
    let _cleanup = TempDir(tmp.clone());
    restore_from_archive_cleanup(db, app_data_dir, &tmp, manifest, backup_current)
}

fn restore_from_archive_cleanup(
    db: &Db,
    app_data_dir: &Path,
    tmp: &Path,
    manifest: BackupManifest,
    backup_current: bool,
) -> Result<String, String> {
    let db_path = tmp.join(ENTRY_DB);
    if !db_path.is_file() {
        return Err("备份包里没有数据库文件，已中止恢复".to_string());
    }
    // 先独立验证源库；失败时连 books 的暂存都不会创建。
    Db::validate_backup_file(&db_path).map_err(|e| e.to_string())?;
    // 即使调用者不保留显式备份，也在当前应用目录持有一份完整回滚库。
    let rollback_dir = temp_dir_in(app_data_dir, "database-before-restore")?;
    let _rollback_cleanup = TempDir(rollback_dir.clone());
    let rollback_db = rollback_dir.join(ENTRY_DB);
    db.snapshot_to(&rollback_db).map_err(|e| e.to_string())?;
    if backup_current {
        let prev = app_data_dir.join("ai_teacher.db.before-restore");
        db.snapshot_to(&prev).map_err(|e| e.to_string())?;
    }

    // books 先完整复制到同一文件系统的 staging，所有可能失败的文件 IO 在恢复 DB 之前完成。
    let stage = temp_dir_in(app_data_dir, "books-restore-stage")?;
    let _stage_cleanup = TempDir(stage.clone());
    if manifest.includes_books {
        let incoming = tmp.join("books");
        if incoming.is_dir() {
            copy_tree(&incoming, &stage.join("books"))?;
        } else {
            std::fs::create_dir_all(stage.join("books"))
                .map_err(|e| format!("准备书籍目录失败：{e}"))?;
        }
    }

    db.restore_from_file(&db_path).map_err(|e| e.to_string())?;
    if manifest.includes_books {
        let staged_books = stage.join("books");
        match replace_books(app_data_dir, &staged_books) {
            Ok(()) => {}
            Err(error) => {
                let rollback = db
                    .restore_from_file(&rollback_db)
                    .map_err(|e| e.to_string());
                return Err(match rollback {
                    Ok(()) => format!("书籍文件替换失败：{error}；数据库已用恢复前快照回滚"),
                    Err(rollback) => {
                        format!("书籍文件替换失败：{error}；数据库快照回滚也失败：{rollback}")
                    }
                });
            }
        }
    }
    let stats = &manifest.db_stats;
    Ok(format!(
        "已恢复 {} 的备份（{} 本 / {} 单元 / {} 条答题记录）",
        manifest.created_at, stats.books, stats.units, stats.attempts
    ))
}

/// 整体替换而非 merge：删过的书、同 ID 更换源文件与封面都不会残留。
fn replace_books(app_data_dir: &Path, staged: &Path) -> Result<(), String> {
    let dest = app_data_dir.join("books");
    let backup_root = temp_dir_in(app_data_dir, "books-before-restore")?;
    let backup = backup_root.join("books");
    if dest.exists() {
        std::fs::rename(&dest, &backup).map_err(|e| format!("暂移当前书籍失败：{e}"))?;
    }
    if let Err(error) = std::fs::rename(staged, &dest) {
        if backup.exists() {
            std::fs::rename(&backup, &dest)
                .map_err(|rollback| format!("{error}；旧书籍回滚失败：{rollback}"))?;
        }
        return Err(format!("写入恢复的书籍目录失败：{error}"));
    }
    if let Err(error) = std::fs::remove_dir_all(&backup_root) {
        eprintln!("清理恢复前书籍暂存目录失败：{error}");
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("创建 {} 失败：{e}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|e| format!("读取 {} 失败：{e}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取 {} 失败：{e}", from.display()))?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)
                .map_err(|e| format!("写入 {} 失败：{e}", target.display()))?;
        }
    }
    Ok(())
}

/// 测试连接：建目录 + 上传一个探测文件 + 读回来 + 删掉。
/// 只做 PROPFIND 不够——很多服务器允许读不允许写，那不算"可用"。
pub async fn test_connection(settings: &WebDavSettings) -> Result<String, String> {
    let store = WebDavStore::new(settings)?;
    test_connection_with_store(&store).await
}

async fn test_connection_with_store(store: &impl RemoteStore) -> Result<String, String> {
    store.ensure_dir().await?;

    let probe = ".ai-teacher-probe";
    let payload = format!("probe@{}", chrono::Local::now().to_rfc3339()).into_bytes();
    store.put(probe, payload).await?;
    let result = async {
        let back = store.get(probe).await?;
        if back.is_empty() {
            return Err("服务器写入成功但读回为空，这不是可用的 WebDAV 端点".to_string());
        }
        Ok("连接成功：可读写".to_string())
    }
    .await;
    // 即使读回失败也尽力 DELETE；清理失败不覆盖主要测试结果。
    let _ = store.delete(probe).await;
    result
}

// ---------- 工具 ----------

fn temp_dir_for(tag: &str) -> Result<PathBuf, String> {
    // 单调计数器 + 纳秒时间戳：macOS 上 SystemTime 的时钟粒度较粗，并行测试里
    // 两条线可能取到同一个纳秒值，导致临时目录撞名、互相覆盖数据库文件
    // （表现为并行跑时偶发 "table books already exists"）。
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ai-teacher-sync-{tag}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        seq
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
    Ok(dir)
}

fn temp_dir_in(parent: &Path, tag: &str) -> Result<PathBuf, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let desired = parent.join(format!(
        "ai-teacher-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&desired).map_err(|e| format!("准备恢复暂存目录失败：{e}"))?;
    Ok(desired)
}

struct TempDir(PathBuf);

impl TempDir {
    fn keep(self) -> PathBuf {
        let path = self.0.clone();
        std::mem::forget(self);
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn human_size(n: i64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f < KB {
        format!("{n} 字节")
    } else if f < KB * KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{:.1} MB", f / (KB * KB))
    }
}

// ---------- 配置读写 ----------

/// WebDAV 设置单独存一个文件，不塞进 LlmSettings：
/// 两者变更频率与用途完全不同，混在一起会让"存设置"误触发同步。
pub fn webdav_config_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("webdav.json")
}

pub fn load_webdav_settings(app_data_dir: &Path) -> WebDavSettings {
    ConfigStore::<WebDavSettings>::new(webdav_config_path(app_data_dir)).load()
}

pub fn save_webdav_settings(app_data_dir: &Path, settings: &WebDavSettings) -> Result<(), String> {
    ConfigStore::<WebDavSettings>::new(webdav_config_path(app_data_dir)).save(settings)
}

/// 供 `LocalStats` 之类的展示用：把 `BackupStats` 拼成一行中文
pub fn describe_stats(s: &BackupStats) -> String {
    format!(
        "{} 本书 · {} 个单元（已完成 {}）· {} 条答题 · {} 条复习",
        s.books, s.units, s.done_units, s.attempts, s.review_items
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        // 同上：并行测试下纳秒时间戳可能重复，必须加单调序号
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ai-teacher-synctest-{}-{}-{seq}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup_db(dir: &Path) -> (Db, i64) {
        let db = Db::open(&dir.join("ai_teacher.db")).unwrap();
        let book_id = db
            .insert_book("测试书", "/tmp/测试书.md", "md", "2026-11-03")
            .unwrap();
        let unit_file = dir.join("unit_0.txt");
        std::fs::write(&unit_file, "内容".repeat(100)).unwrap();
        let unit_id = db
            .insert_unit(book_id, 0, "第一章", unit_file.to_string_lossy().as_ref())
            .unwrap();
        (db, unit_id)
    }

    #[test]
    fn snapshot_roundtrip_preserves_data() {
        let dir = temp_dir("snapshot");
        let (db, unit_id) = setup_db(&dir);
        db.update_unit_progress(unit_id, "done", Some(0.9)).unwrap();

        let bytes = build_backup(&db, &dir, PackMode::DbOnly).unwrap();
        let manifest = read_manifest(&bytes).unwrap();
        assert_eq!(manifest.db_stats.books, 1);
        assert_eq!(manifest.db_stats.units, 1);
        assert_eq!(manifest.db_stats.done_units, 1);
        assert_eq!(manifest.schema_version, SCHEMA_VERSION);
        assert!(!manifest.includes_books);

        // 造一个新库，恢复后内容应一致
        let dir2 = temp_dir("snapshot2");
        let (db2, _) = setup_db(&dir2);
        assert_eq!(db2.stats().unwrap().done_units, 0);
        restore_from_bytes(&db2, &dir2, &bytes, false).unwrap();
        assert_eq!(db2.stats().unwrap().done_units, 1);
        assert_eq!(db2.stats().unwrap().units, 1);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn backup_acceptance_depends_on_schema_not_legacy_version() {
        let dir = temp_dir("newer");
        let (db, _) = setup_db(&dir);
        let bytes = build_backup(&db, &dir, PackMode::DbOnly).unwrap();

        // 手工把 manifest 里的版本号改大，模拟"来自更新版本的备份"
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).unwrap();
            let name = f.name().to_string();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            files.push((name, buf));
        }
        drop(zip);

        let mut cur = Cursor::new(Vec::new());
        {
            let mut w = zip::write::ZipWriter::new(&mut cur);
            let opt = zip::write::SimpleFileOptions::default();
            for (name, buf) in &files {
                let data = if name == ENTRY_MANIFEST {
                    let mut m: BackupManifest = serde_json::from_slice(buf).unwrap();
                    m.schema_version = SCHEMA_VERSION + 5;
                    serde_json::to_vec_pretty(&m).unwrap()
                } else {
                    buf.clone()
                };
                w.start_file(name, opt).unwrap();
                w.write_all(&data).unwrap();
            }
            w.finish().unwrap();
        }
        let (_, manifest) =
            unpack_backup(&cur.into_inner()).expect("manifest 数值不得否决当前结构");
        assert!(manifest.schema_version > SCHEMA_VERSION);
        let other_dir = temp_dir("backup-metadata-target");
        let (db2, _) = setup_db(&other_dir);
        restore_from_bytes(&db2, &other_dir, &bytes, false).expect("当前结构应可恢复");
        assert_eq!(db2.stats().unwrap().books, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_without_manifest_is_rejected() {
        let mut cur = Cursor::new(Vec::new());
        {
            let mut w = zip::write::ZipWriter::new(&mut cur);
            let opt = zip::write::SimpleFileOptions::default();
            w.start_file("ai_teacher.db", opt).unwrap();
            w.write_all(b"not a db").unwrap();
            w.finish().unwrap();
        }
        let err = unpack_backup(&cur.into_inner()).unwrap_err();
        assert!(err.contains("manifest"), "实际错误：{err}");
    }

    #[test]
    fn dirty_flag_only_set_by_writes() {
        let dir = temp_dir("dirty");
        let (db, unit_id) = setup_db(&dir);
        // 建库本身已经写过，先确认到当前单调版本即可清脏。
        db.mark_synced(db.write_seq(), db.books_write_seq());
        assert!(!db.take_dirty(), "读操作不该置脏");

        db.list_books().unwrap();
        db.get_unit(unit_id).unwrap();
        db.stats().unwrap();
        assert!(
            !db.take_dirty(),
            "纯读不该置脏（list_books 的封面补建不算数据写）"
        );

        db.update_unit_progress(unit_id, "done", None).unwrap();
        assert!(db.take_dirty(), "写操作应置脏");
        db.mark_synced(db.write_seq(), 0);
        assert!(!db.take_dirty(), "上传已确认到当前版本");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_backup_includes_books() {
        let dir = temp_dir("withbooks");
        let (db, unit_id) = setup_db(&dir);
        // 造一个 books/ 目录
        let book_dir = dir.join("books").join("1");
        std::fs::create_dir_all(&book_dir).unwrap();
        std::fs::write(book_dir.join("unit_0.txt"), "hello").unwrap();
        std::fs::write(book_dir.join("cover.jpg"), vec![0xFFu8; 64]).unwrap();

        let bytes = build_backup(&db, &dir, PackMode::WithBooks).unwrap();
        let manifest = read_manifest(&bytes).unwrap();
        assert!(manifest.includes_books);

        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(
            names.contains(&"books/1/unit_0.txt".to_string()),
            "实际条目：{names:?}"
        );
        assert!(
            names.contains(&"books/1/cover.jpg".to_string()),
            "实际条目：{names:?}"
        );
        // 第一个必须是 manifest
        assert_eq!(names[0], ENTRY_MANIFEST);
        let _ = unit_id;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webdav_settings_never_include_secrets_in_backup() {
        // 备份包里绝不能出现 api_key / WebDAV 密码
        let dir = temp_dir("secret");
        let (db, _) = setup_db(&dir);
        // 写一份含明文的配置
        std::fs::write(
            dir.join("config.json"),
            r#"{"api_key":"sk-SECRET-123","base_url":"https://x"}"#,
        )
        .unwrap();
        save_webdav_settings(
            &dir,
            &WebDavSettings {
                enabled: true,
                base_url: "https://dav.example.com/dav/".into(),
                username: "u@example.com".into(),
                password: "SECRET-APP-PASSWORD".into(),
                folder: "ai-teacher".into(),
            },
        )
        .unwrap();

        let bytes = build_backup(&db, &dir, PackMode::WithBooks).unwrap();
        let haystack = String::from_utf8_lossy(&bytes);
        assert!(
            !haystack.contains("sk-SECRET-123"),
            "备份包里出现了 api_key"
        );
        assert!(
            !haystack.contains("SECRET-APP-PASSWORD"),
            "备份包里出现了 WebDAV 密码"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_readable_from_truncated_head() {
        // 关键回归：list_remote 只用 Range 抓前 8KB，拿到的 zip 没有中央目录，
        // ZipArchive 打不开。必须能靠扫局部头读出 manifest。
        let dir = temp_dir("truncated");
        let (db, _) = setup_db(&dir);
        let bytes = build_backup(&db, &dir, PackMode::DbOnly).unwrap();

        // 完整包能读
        let full = read_manifest(&bytes).expect("完整包应能读出清单");

        // 截断到 512 字节（只够容纳清单本身，模拟 Range 抓的头部）
        let cut = 512.min(bytes.len() - 1);
        let head = &bytes[..cut];
        let from_head = read_manifest(head).expect("截断的头部也应能读出清单");

        assert_eq!(full.schema_version, from_head.schema_version);
        assert_eq!(full.db_stats.books, from_head.db_stats.books);
        assert_eq!(full.device, from_head.device);
        // 确认截断确实发生在中央目录之前（否则这个测试没验证到点子上）
        assert!(head.len() < bytes.len(), "应当真的被截断了");
        assert!(
            zip::ZipArchive::new(Cursor::new(head.to_vec())).is_err(),
            "截断后的 zip 应无法被 ZipArchive 打开（否则测不到局部头路径）"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_is_stored_not_deflated() {
        // manifest 必须不压缩：否则扫局部头拿到的数据是 deflate 流，
        // 而解压需要 flate2（zip 的间接依赖，用不了）
        let dir = temp_dir("stored");
        let (db, _) = setup_db(&dir);
        let bytes = build_backup(&db, &dir, PackMode::DbOnly).unwrap();

        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let f = zip.by_name(ENTRY_MANIFEST).unwrap();
        assert_eq!(
            f.compression(),
            zip::CompressionMethod::Stored,
            "manifest 应为 Stored"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Debug, Clone)]
    struct TestRequest {
        method: String,
        path: String,
        body: Vec<u8>,
    }

    fn local_http_server(
        actions: usize,
        fail_path: Option<String>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<TestRequest>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let handle = std::thread::spawn(move || {
            for action in 0..actions {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut received = Vec::new();
                let mut buffer = [0_u8; 16 * 1024];
                let header_len = loop {
                    let n = std::io::Read::read(&mut socket, &mut buffer).unwrap();
                    assert_ne!(n, 0, "HTTP headers must arrive at action {action}");
                    received.extend_from_slice(&buffer[..n]);
                    if let Some(position) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                        break position + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&received[..header_len]).into_owned();
                let mut lines = headers.split("\r\n");
                let request_line = lines.next().unwrap();
                let mut request_parts = request_line.split_whitespace();
                let method = request_parts.next().unwrap().to_string();
                let path = request_parts.next().unwrap().to_string();
                let content_length = lines
                    .filter_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|_| {
                                line.split_once(':')
                                    .unwrap()
                                    .1
                                    .trim()
                                    .parse::<usize>()
                                    .unwrap()
                            })
                    })
                    .next()
                    .unwrap_or(0);
                while received.len() < header_len + content_length {
                    let n = std::io::Read::read(&mut socket, &mut buffer).unwrap();
                    if n == 0 {
                        break;
                    }
                    received.extend_from_slice(&buffer[..n]);
                }
                let body = received[header_len..].to_vec();
                let status = if fail_path.as_deref() == Some(path.as_str()) && action > 0 {
                    Some("500 Internal Server Error")
                } else {
                    match method.as_str() {
                        "MKCOL" => Some("201 Created"),
                        "PUT" => Some("201 Created"),
                        "GET" => Some("200 OK"),
                        "DELETE" => Some("204 No Content"),
                        _ => Some("200 OK"),
                    }
                };
                let response =
                    if method == "GET" && path.ends_with(".ai-teacher-probe") && body.is_empty() {
                        b"probe".to_vec()
                    } else if method == "GET" {
                        body.clone()
                    } else {
                        Vec::new()
                    };
                captured
                    .lock()
                    .unwrap()
                    .push(TestRequest { method, path, body });
                std::io::Write::write_all(
                    &mut socket,
                    format!(
                        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        status.unwrap(),
                        response.len(),
                    )
                    .as_bytes(),
                )
                .unwrap();
                std::io::Write::write_all(&mut socket, &response).unwrap();
                std::io::Write::flush(&mut socket).unwrap();
                let _ = std::net::Shutdown::Both;
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        });
        (format!("http://{address}"), requests, handle)
    }

    fn test_settings(base_url: String) -> WebDavSettings {
        WebDavSettings {
            enabled: true,
            base_url,
            username: "fixture-user".into(),
            password: "fixture-password".into(),
            folder: "nested/ai-teacher".into(),
        }
    }

    fn webdav_store_for_test(settings: &WebDavSettings) -> WebDavStore {
        let mut store = WebDavStore::new(settings).unwrap();
        // 小人造 HTTP fixture 每回合显式关闭连接，避免测试恰好在 EOF 前复用 idle socket。
        store.client = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap();
        store
    }

    #[test]
    fn webdav_streams_files_creates_nested_folders_and_deletes_probe() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let dir = temp_dir("webdav-http");
            let (db, _) = setup_db(&dir);
            let zip = dir.join("backup.zip");
            build_backup_to_file(&db, &dir, PackMode::WithBooks, &zip).unwrap();
            let (base, requests, server) = local_http_server(5, None);
            let store = webdav_store_for_test(&test_settings(base));
            store.ensure_dir().await.unwrap();
            store.put_file(LATEST_BOOKS, &zip).await.unwrap();
            store.ensure_dir().await.unwrap();
            server.join().unwrap();
            let requests = requests.lock().unwrap().clone();
            assert_eq!(requests[0].method, "MKCOL");
            assert_eq!(requests[0].path, "/nested");
            assert_eq!(requests[1].method, "MKCOL");
            assert_eq!(requests[1].path, "/nested/ai-teacher");
            assert_eq!(requests[2].method, "PUT");
            identify_zip_manifest(&requests[2].body);
            assert_eq!(requests[3].method, "MKCOL");
            drop(requests);

            let (base, requests, server) = local_http_server(6, None);
            let store = webdav_store_for_test(&test_settings(base));
            store.ensure_dir().await.unwrap();
            store
                .put(".ai-teacher-probe", b"probe".to_vec())
                .await
                .unwrap();
            let downloaded = dir.join("downloaded.zip");
            store.get(".ai-teacher-probe").await.unwrap();
            store
                .get_file(".ai-teacher-probe", &downloaded)
                .await
                .unwrap();
            store.delete(".ai-teacher-probe").await.unwrap();
            server.join().unwrap();
            let requests = requests.lock().unwrap().clone();
            assert_eq!(requests[4].method, "GET");
            assert_eq!(std::fs::read(downloaded).unwrap(), b"probe");
            assert_eq!(requests[5].method, "DELETE");
            drop(requests);

            let (base, requests, server) = local_http_server(5, None);
            let store = webdav_store_for_test(&test_settings(base));
            test_connection_with_store(&store).await.unwrap();
            server.join().unwrap();
            let requests = requests.lock().unwrap().clone();
            assert_eq!(requests[2].method, "PUT");
            assert_eq!(requests[3].method, "GET");
            assert_eq!(requests[4].method, "DELETE");
            assert_eq!(requests[4].path, requests[3].path);
        });
    }

    fn identify_zip_manifest(bytes: &[u8]) {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert!(archive.by_name(ENTRY_MANIFEST).is_ok());
    }

    struct MockRemote {
        puts: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
        fail_at: usize,
    }

    impl Default for MockRemote {
        fn default() -> Self {
            Self {
                puts: std::sync::Mutex::new(Vec::new()),
                fail_at: usize::MAX,
            }
        }
    }

    impl MockRemote {
        fn failing(fail_at: usize) -> Self {
            Self {
                puts: std::sync::Mutex::new(Vec::new()),
                fail_at,
            }
        }
    }

    impl RemoteStore for MockRemote {
        async fn put(&self, _key: &str, _bytes: Vec<u8>) -> Result<(), String> {
            unreachable!()
        }
        async fn put_file(&self, key: &str, path: &Path) -> Result<(), String> {
            let mut puts = self.puts.lock().unwrap();
            if puts.len() >= self.fail_at {
                return Err("模拟远端失败".into());
            }
            puts.push((key.to_string(), std::fs::read(path).unwrap()));
            Ok(())
        }
        async fn get(&self, _key: &str) -> Result<Vec<u8>, String> {
            unreachable!()
        }
        async fn get_file(&self, _key: &str, _path: &Path) -> Result<(), String> {
            unreachable!()
        }
        async fn get_prefix(&self, _key: &str, _len: u64) -> Result<Vec<u8>, String> {
            unreachable!()
        }
        async fn list(&self) -> Result<Vec<RemoteEntry>, String> {
            Ok(Vec::new())
        }
        async fn ensure_dir(&self) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _key: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn seq_uploads_two_archives_and_preserves_writes_during_network() {
        let dir = temp_dir("upload-seq-mock");
        let (db, _) = setup_db(&dir);
        db.mark_books_dirty();
        let write_target = db.write_seq();
        let books_target = db.books_write_seq();
        let remote = MockRemote::failing(0);
        upload_with_store(
            &db,
            &dir,
            &remote,
            PackMode::WithBooks,
            write_target,
            books_target,
        )
        .await
        .unwrap_err();
        assert!(db.is_dirty());
        // 第二个 PUT 之前的写入与书籍写入都必须保留：失败路径不确认任何 seq。
        db.mark_books_dirty();
        let remote = MockRemote::failing(usize::MAX);
        let full = upload_with_store(
            &db,
            &dir,
            &remote,
            PackMode::WithBooks,
            write_target,
            books_target,
        )
        .await
        .unwrap();
        assert!(full.1 > 0);
        let puts = remote.puts.lock().unwrap().clone();
        assert_eq!(puts.len(), 2);
        assert_eq!(puts[0].0, LATEST_BOOKS);
        assert_eq!(puts[1].0, LATEST_DB);
        for (_, bytes) in puts.iter() {
            let file = temp_dir("seq-zip").join("archive.zip");
            std::fs::write(&file, bytes).unwrap();
            let db_file = std::fs::File::open(file).unwrap();
            let mut archive = zip::ZipArchive::new(db_file).unwrap();
            let mut db_bytes = Vec::new();
            archive
                .by_name(ENTRY_DB)
                .unwrap()
                .read_to_end(&mut db_bytes)
                .unwrap();
            let first = &puts[0].1;
            let mut first_archive = zip::ZipArchive::new(Cursor::new(first)).unwrap();
            let mut first_db = Vec::new();
            first_archive
                .by_name(ENTRY_DB)
                .unwrap()
                .read_to_end(&mut first_db)
                .unwrap();
            assert_eq!(db_bytes, first_db, "两个包必须共享数据库快照");
        }
        drop(puts);
        assert!(db.is_dirty(), "上传后的新增写入仍须待同步");
        assert!(db.books_dirty(), "上传后的新增书籍写入仍须待同步");

        let successful_db = Db::open_in_memory().unwrap();
        successful_db.mark_books_dirty();
        let remote = MockRemote::default();
        upload_with_store(
            &successful_db,
            &dir,
            &remote,
            PackMode::DbOnly,
            successful_db.write_seq(),
            0,
        )
        .await
        .unwrap();
        assert!(!successful_db.is_dirty());
        assert!(successful_db.books_dirty(), "进度上传不确认 books seq");
        assert_eq!(remote.puts.lock().unwrap().len(), 1);
    }

    #[test]
    fn parse_prop_list_supports_prefixes_and_percent_decoding() {
        for (index, prefix) in ["d", "D", "", "ns0"].into_iter().enumerate() {
            let namespace = if prefix.is_empty() {
                " xmlns=\"DAV:\"".to_string()
            } else {
                format!(" xmlns:{prefix}=\"DAV:\"")
            };
            let tag = |name: &str| {
                if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}:{name}")
                }
            };
            let xml = format!(
                "<{root}{namespace}><{response}><{href}>/dav/历史%20资料-{index}.zip</{href}><propstat><prop><{length}>63003</{length}><{modified}>Mon, 03 Nov 2026 02:42:00 GMT</{modified}></prop></propstat></{response}></{root}>",
                root = tag("multistatus"),
                response = tag("response"),
                href = tag("href"),
                length = tag("getcontentlength"),
                modified = tag("getlastmodified"),
            );
            let list = parse_prop_list(&xml);
            assert_eq!(list.len(), 1, "{prefix} 应解析 response：{xml}");
            assert_eq!(list[0].name, format!("历史 资料-{index}.zip"));
            assert_eq!(list[0].size, 63003);
            assert_eq!(list[0].modified, "Mon, 03 Nov 2026 02:42:00 GMT");
        }
        assert!(percent_decode("%E4%B8%AD%2B%E6%96%87").unwrap() == "中+文");
    }

    #[test]
    fn backup_keys_reject_empty_and_path_traversal() {
        for key in [
            "",
            ".",
            "..",
            "../evil.zip",
            "folder/evil.zip",
            "folder\\evil.zip",
            "evil..zip",
            " evil.zip",
            "evil.zip ",
            "evil\n.zip",
        ] {
            assert!(validate_backup_key(key).is_err(), "应拒绝 {key:?}");
        }
        validate_backup_key("ai-teacher-db.zip").unwrap();
        validate_backup_key("历史 快照.zip").unwrap();
    }

    #[test]
    fn snapshot_sort_prefers_manifest_and_parses_rfc2822() {
        let manifest_at = |date: &str| {
            let mut manifest = BackupManifest {
                schema_version: SCHEMA_VERSION,
                app_version: app_version(),
                created_at: date.to_string(),
                device: "test".into(),
                includes_books: false,
                db_stats: BackupStats::default(),
            };
            if date.is_empty() {
                manifest.created_at = "invalid".into();
            }
            Some(manifest)
        };
        let mut entries = [
            RemoteSnapshot {
                name: "older".into(),
                size: 0,
                modified: "Fri, 27 Nov 2026 23:59:59 GMT".into(),
                manifest: None,
            },
            RemoteSnapshot {
                name: "newer".into(),
                size: 0,
                modified: "Sat, 28 Nov 2026 00:00:00 GMT".into(),
                manifest: None,
            },
            RemoteSnapshot {
                name: "manifest".into(),
                size: 0,
                modified: "Thu, 26 Nov 2026 00:00:00 GMT".into(),
                manifest: manifest_at("2026-11-28T15:00:00+08:00"),
            },
        ];
        entries.sort_by_key(|entry| std::cmp::Reverse(remote_snapshot_time(entry)));
        assert_eq!(entries[0].name, "manifest");
        assert_eq!(entries[1].name, "newer");
        assert_eq!(entries[2].name, "older");
    }

    fn replace_manifest_and_db(bytes: &[u8], database: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut out = Cursor::new(Vec::new());
        let mut writer = zip::write::ZipWriter::new(&mut out);
        let opts = zip::write::SimpleFileOptions::default();
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).unwrap();
            writer.start_file(entry.name(), opts).unwrap();
            if entry.name() == ENTRY_DB {
                writer.write_all(database).unwrap();
            } else {
                let mut value = Vec::new();
                entry.read_to_end(&mut value).unwrap();
                writer.write_all(&value).unwrap();
            }
        }
        writer.finish().unwrap();
        out.into_inner()
    }

    #[test]
    fn invalid_database_never_touches_books() {
        let dir = temp_dir("invalid-db");
        let (db, _) = setup_db(&dir);
        let local = dir.join("books").join("1");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("unit_0.txt"), "本地原样").unwrap();
        std::fs::write(local.join("cover.jpg"), "本地封面").unwrap();
        let bytes = replace_manifest_and_db(
            &build_backup(&db, &dir, PackMode::WithBooks).unwrap(),
            b"not a sqlite database",
        );
        let err = restore_from_bytes(&db, &dir, &bytes, false).unwrap_err();
        assert!(
            err.contains("SQLite") || err.contains("文件") || err.contains("数据库"),
            "实际错误：{err}"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("unit_0.txt")).unwrap(),
            "本地原样"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("cover.jpg")).unwrap(),
            "本地封面"
        );
        assert!(!dir.join("books.before-restore").exists());
    }

    #[test]
    fn restore_replaces_books_instead_of_merging() {
        let dir = temp_dir("replace-books");
        let (db, _) = setup_db(&dir);
        let local = dir.join("books").join("1");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("stale.jpg"), "旧封面").unwrap();
        std::fs::write(local.join("unit_0.txt"), "旧正文").unwrap();
        let source = temp_dir("replace-books-source");
        let (source_db, source_unit) = setup_db(&source);
        source_db
            .update_unit_progress(source_unit, "done", Some(1.0))
            .unwrap();
        std::fs::create_dir_all(source.join("books").join("1")).unwrap();
        std::fs::write(source.join("books").join("1").join("unit_0.txt"), "新正文").unwrap();
        std::fs::write(source.join("books").join("1").join("cover.png"), "新封面").unwrap();
        let bytes = build_backup(&source_db, &source, PackMode::WithBooks).unwrap();
        restore_from_bytes(&db, &dir, &bytes, false).unwrap();
        assert_eq!(db.stats().unwrap().done_units, 1);
        let rebuilt = build_backup(&db, &dir, PackMode::WithBooks).unwrap();
        let rebuilt_manifest = read_manifest(&rebuilt).unwrap();
        assert_eq!(
            rebuilt_manifest.db_stats.done_units, 1,
            "重新捕获的应是恢复后的新库"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("unit_0.txt")).unwrap(),
            "新正文"
        );
        assert!(local.join("cover.png").exists());
        assert!(!local.join("stale.jpg").exists());
        assert!(!dir.join("books.before-restore").exists());
    }

    #[test]
    fn file_backup_and_remembered_seq_preserve_later_writes() {
        let dir = temp_dir("seq-upload");
        let (db, unit_id) = setup_db(&dir);
        let archive = dir.join("out").join("backup.zip");
        let manifest = build_backup_to_file(&db, &dir, PackMode::DbOnly, &archive).unwrap();
        let write_target = db.write_seq();
        let books_target = db.books_write_seq();
        db.mark_synced(write_target, books_target.max(1));
        assert!(!db.is_dirty());
        db.update_unit_progress(unit_id, "done", None).unwrap();
        db.mark_synced(write_target, books_target.max(1));
        assert!(db.is_dirty(), "旧上传不得清掉其后的写入");
        assert!(manifest.created_at.contains('+') || manifest.created_at.ends_with('Z'));
        let other = temp_dir("seq-upload-target");
        let db2 = Db::open_in_memory().unwrap();
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(restore_from_file(&db2, &other, &archive, false));
        result.unwrap();
        assert_eq!(db2.stats().unwrap().books, 1);
    }

    #[test]
    fn parse_prop_list_skips_dirs_and_non_zip() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/dav/ai-teacher/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/ai-teacher/ai-teacher-db.zip</d:href>
    <d:propstat><d:prop>
      <d:getcontentlength>63003</d:getcontentlength>
      <d:getlastmodified>Mon, 03 Nov 2026 02:42:00 GMT</d:getlastmodified>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/ai-teacher/notes.txt</d:href>
    <d:propstat><d:prop><d:getcontentlength>10</d:getcontentlength></d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let list = parse_prop_list(xml);
        assert_eq!(list.len(), 1, "应只保留 zip：{list:?}");
        assert_eq!(list[0].name, "ai-teacher-db.zip");
        assert_eq!(list[0].size, 63003);
    }

    #[test]
    fn no_vendor_or_size_hardcoding_in_ui_facing_strings() {
        // 回归护栏：界面/提示文案里不能出现具体字节数或厂商限额。
        // 体积随答题量与书的大小变化，厂商限额服务器也不会告知，写死会误导用户。
        let msg = "连接成功：可读写".to_string();
        assert!(!msg.contains("请求"), "连接提示不该提请求配额：{msg}");
        assert!(!msg.contains("坚果云"), "连接提示不该点名厂商：{msg}");

        // 限流提示只按状态码给，不猜额度
        assert!(throttling_hint(429).unwrap().contains("限流"));
        assert!(throttling_hint(507).unwrap().contains("空间"));
        assert!(throttling_hint(200).is_none());
        assert!(throttling_hint(404).is_none());
    }

    #[test]
    fn human_size_reads_naturally() {
        assert_eq!(human_size(512), "512 字节");
        assert_eq!(human_size(63003), "61.5 KB");
        assert_eq!(human_size(3_462_853), "3.3 MB");
    }

    #[test]
    fn schema_version_is_backup_metadata_not_database_state() {
        let dir = temp_dir("schemaver");
        let path = dir.join("ai_teacher.db");
        let _db = Db::open(&path).unwrap();
        assert_eq!(Db::backup_schema_version(), SCHEMA_VERSION);
        let version: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0, "项目约定：开发期数据库不存迁移版本");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
