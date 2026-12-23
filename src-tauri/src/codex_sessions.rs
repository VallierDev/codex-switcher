//! Codex 本地 session jsonl 扫描器。
//!
//! 目录布局：`~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`
//! 第一行类型 `session_meta`，payload 含 id / cwd / cli_version / timestamp / model_provider。
//! 后续行混杂 event_msg / response_item / turn_context；其中：
//!   - event_msg + payload.type=user_message 含 payload.message（首条用户输入）
//!   - turn_context payload 含 model 字段
//!
//! 这里只读首行 + 前 N 行（默认 60），避免把整个 jsonl（动辄几 MB）读进内存。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// 单个 Codex 本地 session 的精简元信息
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CodexSession {
    pub session_id: String,
    pub rollout_path: String,
    pub started_at: DateTime<Utc>,
    pub cwd: Option<String>,
    pub cli_version: Option<String>,
    pub first_user_text: Option<String>,
    pub model: Option<String>,
}

/// 扫描 `~/.codex/sessions`，按 started_at desc 返回。
///
/// 过滤条件：
/// - `limit`：截断到前 N 条（默认 50）
/// - `project_filter`：cwd 的子串大小写不敏感匹配
/// - `days_back`：只保留 started_at >= now-days_back 的（默认 14 天）
pub fn list_codex_sessions(
    limit: Option<usize>,
    project_filter: Option<String>,
    days_back: Option<u32>,
) -> Result<Vec<CodexSession>, String> {
    let limit = limit.unwrap_or(50);
    let days_back = days_back.unwrap_or(14);
    let filter_lower = project_filter.map(|s| s.to_lowercase());

    let root = sessions_root();
    if !root.exists() {
        return Ok(Vec::new());
    }

    let cutoff = Utc::now() - chrono::Duration::days(days_back as i64);

    // 收集所有候选 jsonl 路径
    let files = walk_jsonl(&root);

    // 解析每个文件的首行（+ 前几行抓 first_user_text/model）
    let mut sessions: Vec<CodexSession> = Vec::new();
    for path in files {
        match parse_session_head(&path) {
            Ok(Some(s)) => {
                if s.started_at < cutoff {
                    continue;
                }
                if let Some(ref f) = filter_lower {
                    let cwd_l = s.cwd.as_deref().unwrap_or("").to_lowercase();
                    if !cwd_l.contains(f) {
                        continue;
                    }
                }
                sessions.push(s);
            }
            Ok(None) => continue,
            Err(e) => {
                eprintln!("[CodexSessions] 解析 {} 失败: {}", path.display(), e);
                continue;
            }
        }
    }

    // 按 started_at desc 排序
    sessions.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    sessions.truncate(limit);
    Ok(sessions)
}

fn sessions_root() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".codex").join("sessions"))
        .unwrap_or_else(|| PathBuf::from(".codex/sessions"))
}

/// 检测"当前活跃的 codex 会话"：
/// 扫 `~/.codex/sessions` 下所有 rollout-*.jsonl，按文件 mtime 选最新一条；
/// 若该文件在 `window_secs` 秒内被更新过则返回该 session 的元信息，否则返回 None。
///
/// 用于 UI "绑定到当前活跃会话" 按钮：用户在 codex 里刚发完 / 正在发消息时，
/// 对应的 rollout 文件刚被写过，mtime 在窗口内 → 自动定位到那个 session_id。
pub fn detect_active_session(window_secs: u64) -> Option<CodexSession> {
    use std::time::SystemTime;
    let root = sessions_root();
    if !root.exists() {
        return None;
    }
    let files = walk_jsonl(&root);
    // 找 mtime 最新的一条
    let now = SystemTime::now();
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for p in files {
        let mtime = match fs::metadata(&p).and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => continue,
        };
        // 窗口外的直接跳
        if let Ok(age) = now.duration_since(mtime) {
            if age.as_secs() > window_secs {
                continue;
            }
        }
        match &best {
            Some((b, _)) if &mtime <= b => {}
            _ => best = Some((mtime, p)),
        }
    }
    let (_, path) = best?;
    parse_session_head(&path).ok().flatten()
}

/// 递归收集 root 下所有 `rollout-*.jsonl`（YYYY/MM/DD 三层目录结构）。
/// 用标准库 read_dir 实现，避免引入 walkdir 依赖。
fn walk_jsonl(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // YYYY
    let year_dirs = match fs::read_dir(root) {
        Ok(d) => d,
        Err(_) => return out,
    };
    for y in year_dirs.flatten() {
        if !y.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let month_dirs = match fs::read_dir(y.path()) {
            Ok(d) => d,
            Err(_) => continue,
        };
        for m in month_dirs.flatten() {
            if !m.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let day_dirs = match fs::read_dir(m.path()) {
                Ok(d) => d,
                Err(_) => continue,
            };
            for d in day_dirs.flatten() {
                if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let files = match fs::read_dir(d.path()) {
                    Ok(f) => f,
                    Err(_) => continue,
                };
                for f in files.flatten() {
                    let p = f.path();
                    if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                        continue;
                    }
                    if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                        if name.starts_with("rollout-") {
                            out.push(p);
                        }
                    }
                }
            }
        }
    }
    out
}

/// 只读前 ~20 行（首行 session_meta 必须，后续行机会主义抓 first_user_text/model）。
/// 返回 `Ok(None)` 表示文件不像合法 session（首行不是 session_meta，跳过）。
fn parse_session_head(path: &Path) -> Result<Option<CodexSession>, String> {
    let f = fs::File::open(path).map_err(|e| format!("open: {}", e))?;
    let mut reader = BufReader::new(f);

    // 首行
    let mut first_line = String::new();
    if reader
        .read_line(&mut first_line)
        .map_err(|e| format!("read first line: {}", e))?
        == 0
    {
        return Ok(None);
    }
    let first: serde_json::Value = match serde_json::from_str(first_line.trim()) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if first.get("type").and_then(|v| v.as_str()) != Some("session_meta") {
        return Ok(None);
    }
    let payload = first
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let session_id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let session_id = match session_id {
        Some(id) if !id.is_empty() => id,
        _ => return Ok(None),
    };
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let cli_version = payload
        .get("cli_version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    // started_at 优先用 payload.timestamp，回退到顶层 timestamp
    let ts_str = payload
        .get("timestamp")
        .and_then(|v| v.as_str())
        .or_else(|| first.get("timestamp").and_then(|v| v.as_str()));
    let started_at: DateTime<Utc> = match ts_str.and_then(|s| {
        chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    }) {
        Some(t) => t,
        None => Utc::now(), // 兜底
    };

    // 后续 20 行：抓 first_user_text 和 model
    let mut first_user_text: Option<String> = None;
    let mut model: Option<String> = None;
    for _ in 0..20 {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read line: {}", e))?;
        if n == 0 {
            break;
        }
        let v: serde_json::Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let p = v.get("payload").cloned().unwrap_or(serde_json::Value::Null);
        let p_ty = p.get("type").and_then(|x| x.as_str()).unwrap_or("");

        // user_message：event_msg payload.type=user_message
        if first_user_text.is_none() && ty == "event_msg" && p_ty == "user_message" {
            if let Some(msg) = p.get("message").and_then(|x| x.as_str()) {
                first_user_text = Some(clean_user_text(msg));
            }
        }
        // model：通常在 turn_context payload.model 里出现
        if model.is_none() {
            if let Some(m) = p.get("model").and_then(|x| x.as_str()) {
                if !m.is_empty() {
                    model = Some(m.to_string());
                }
            }
        }
        if first_user_text.is_some() && model.is_some() {
            break;
        }
    }

    Ok(Some(CodexSession {
        session_id,
        rollout_path: path.to_string_lossy().to_string(),
        started_at,
        cwd,
        cli_version,
        first_user_text,
        model,
    }))
}

/// 把首条 user message 压成单行 ≤200 字符。
fn clean_user_text(s: &str) -> String {
    let collapsed: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    // 压连续空格
    let mut out = String::with_capacity(collapsed.len().min(220));
    let mut prev_space = false;
    for ch in collapsed.chars() {
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
            out.push(' ');
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    let out = out.trim().to_string();
    // 按 char 截断，避免切坏 UTF-8 多字节
    let truncated: String = out.chars().take(200).collect();
    truncated
}

#[cfg(test)]
mod tests {
    use super::clean_user_text;

    #[test]
    fn clean_user_text_collapses_whitespace_and_truncates() {
        let s = "hello\n\nworld\t   foo";
        assert_eq!(clean_user_text(s), "hello world foo");
        let long = "a".repeat(300);
        assert_eq!(clean_user_text(&long).len(), 200);
    }

    #[test]
    fn clean_user_text_handles_multibyte() {
        // 200 个汉字应被原样保留（每个汉字算 1 char，不会被切坏）
        let zh = "中".repeat(250);
        let cleaned = clean_user_text(&zh);
        assert_eq!(cleaned.chars().count(), 200);
    }
}

#[derive(Serialize)]
pub struct PreviewChat {
    id: String,
    name: String,
    project: Option<String>,
    index_only: bool,
    archived: bool,
    profiles: Vec<String>,
}

fn rollout_id(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    uuid::Uuid::parse_str(id).ok()?;
    Some(id)
}

// Read only session metadata. A rollout may contain hundreds of MB of screenshots.
fn project_from_head(path: &Path) -> Option<String> {
    use std::io::Read;
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut head = String::new();
    BufReader::new(file)
        .take(512 * 1024)
        .read_line(&mut head)
        .ok()?;
    let row: serde_json::Value = serde_json::from_str(&head).ok()?;
    if row["type"] != "session_meta" || row["payload"]["id"].as_str()? != rollout_id(path)? {
        return None;
    }
    row["payload"]["cwd"].as_str().map(String::from)
}

// A GUI app and an IDE may inherit different environments. Only inspect
// recognized Codex roots and additional directories explicitly picked by the user.
#[derive(Default, Serialize)]
pub struct PreviewDiscovery {
    chats: Vec<PreviewChat>,
    profiles: Vec<String>,
    profile_found: bool,
    unreadable: bool,
    missing_homes: Vec<String>,
}

// Check only well-known Codex paths, never crawl an application's data tree.
#[cfg(target_os = "linux")]
fn linux_profile_dirs(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in [dirs::config_dir(), dirs::data_dir()].into_iter().flatten() {
        paths.push(dir.join("codex"));
    }
    for (parent, suffixes) in [
        (".var/app", &[".codex", "config/codex", "data/codex"][..]),
        ("snap", &["current/.codex", "common/.codex"][..]),
    ] {
        if let Ok(apps) = fs::read_dir(home.join(parent)) {
            for app in apps
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            {
                paths.extend(suffixes.iter().map(|suffix| app.path().join(suffix)));
            }
        }
    }
    paths.retain(|p| p.join("session_index.jsonl").is_file() || p.join("sessions").is_dir());
    paths.sort();
    paths
}

// Some clients retain only the ID and name in session_index.jsonl. Look up
// only the cwd and archive flag for known IDs. The optional state database must never be created,
// migrated or queried for prompts. Unknown or locked schemas are harmless.
fn project_database(root: &Path) -> Option<rusqlite::Connection> {
    use rusqlite::{config::DbConfig, Connection, OpenFlags};
    let path = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name();
            let version = file
                .to_str()?
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse::<u32>()
                .ok()?;
            entry
                .file_type()
                .ok()?
                .is_file()
                .then(|| (version, entry.path()))
        })
        .max_by_key(|(version, _)| *version)?
        .1;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::ZERO).ok()?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .ok()?;
    db.query_row("SELECT 1 FROM sqlite_schema WHERE name='threads' AND type='table' AND sql LIKE 'CREATE TABLE %'", [], |_| Ok(())).ok()?;
    Some(db)
}

const PROJECT_QUERY: &str =
    "SELECT CASE WHEN length(cwd) BETWEEN 1 AND 32768 THEN cwd END, archived
     FROM threads WHERE id=?1 LIMIT 1";

fn stored_metadata(stmt: &mut rusqlite::Statement<'_>, id: &str) -> Option<(Option<String>, bool)> {
    stmt.query_row([id], |row| {
        let cwd = row
            .get::<_, Option<String>>(0)?
            .filter(|s| !s.trim().is_empty());
        Ok((cwd, row.get::<_, bool>(1)?))
    })
    .ok()
}

fn preview_roots(extra: &[String], status: &mut PreviewDiscovery) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
        roots.push(PathBuf::from(dir));
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".codex"));
        #[cfg(target_os = "linux")]
        roots.extend(linux_profile_dirs(&home));
        if let Ok(entries) = fs::read_dir(home.join(".codex-switcher/codex-launch")) {
            roots.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }
    roots.extend(extra.iter().map(PathBuf::from).filter(|p| p.is_absolute()));
    let mut seen = std::collections::HashSet::new();
    roots.retain(|p| {
        if !seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone())) {
            return false;
        }
        let mut found = false;
        for (name, dir) in [("sessions", true), ("session_index.jsonl", false)] {
            let path = p.join(name);
            let result = if dir {
                fs::read_dir(path).map(|_| ())
            } else {
                path.symlink_metadata().and_then(|m| {
                    if !m.is_file() {
                        return Err(std::io::ErrorKind::InvalidInput.into());
                    }
                    fs::File::open(path).map(|_| ())
                })
            };
            match result {
                Ok(()) => found = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => status.unreadable = true,
            }
        }
        if !found && extra.iter().any(|s| Path::new(s) == p) {
            status.missing_homes.push(p.to_string_lossy().into_owned());
        }
        status.profile_found |= found;
        found
    });
    roots
}

// A copied profile can contain the same thread under a different project.
// A project rule must never depend on filesystem enumeration order.
fn unique_project(mut paths: impl Iterator<Item = String>) -> Option<String> {
    let first = paths.next()?;
    paths.all(|path| path == first).then_some(first)
}

fn active_project(root: &Path, id: &str) -> Option<String> {
    let stored = project_database(root).and_then(|db| {
        let mut stmt = db.prepare(PROJECT_QUERY).ok()?;
        stored_metadata(&mut stmt, id)
    });
    if matches!(stored, Some((_, true))) {
        return None;
    }
    let file = walk_jsonl(&root.join("sessions"))
        .into_iter()
        .filter(|path| rollout_id(path) == Some(id))
        .max();
    let cwd = stored.and_then(|(cwd, _)| cwd);
    if let Some(path) = file {
        return project_from_head(&path).or(cwd);
    }
    let project = cwd?;
    if let Ok(files) = fs::read_dir(root.join("archived_sessions")) {
        if files
            .flatten()
            .any(|entry| is_archive(&entry) && rollout_id(&entry.path()) == Some(id))
        {
            return None;
        }
    }
    Some(project)
}

fn is_archive(entry: &fs::DirEntry) -> bool {
    entry.file_type().is_ok_and(|t| t.is_file())
        && entry.file_name().to_string_lossy().starts_with("rollout-")
        && entry.path().extension().is_some_and(|ext| ext == "jsonl")
}

pub fn session_project(id: &str, extra: &[String]) -> Option<String> {
    uuid::Uuid::parse_str(id).ok()?;
    let roots = preview_roots(extra, &mut PreviewDiscovery::default());
    unique_project(roots.iter().filter_map(|root| active_project(root, id)))
}

fn preview_chats(root: &Path, unreadable: &mut bool) -> Vec<PreviewChat> {
    let mut names = std::collections::HashMap::new();
    let index = root.join("session_index.jsonl");
    if let Some(file) = index
        .symlink_metadata()
        .ok()
        .filter(|m| m.is_file())
        .and_then(|_| fs::File::open(&index).ok())
    {
        for (order, row) in BufReader::new(file).lines().enumerate() {
            let Ok(line) = row else {
                *unreadable = true;
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(row) = serde_json::from_str::<serde_json::Value>(&line) {
                if let (Some(id), Some(name)) = (row["id"].as_str(), row["thread_name"].as_str()) {
                    if uuid::Uuid::parse_str(id).is_ok() {
                        names.insert(id.to_owned(), (order, name.to_owned()));
                        continue;
                    }
                }
            }
            *unreadable = true;
        }
    }
    let mut files = walk_jsonl(&root.join("sessions"));
    files.sort_unstable_by(|a, b| b.cmp(a));
    let mut seen = std::collections::HashSet::new();
    let mut chats: Vec<_> = files
        .into_iter()
        .filter_map(|path| {
            let id = rollout_id(&path)?.to_owned();
            if !seen.insert(id.clone()) {
                return None;
            }
            let name = names.remove(&id).map(|(_, name)| name).unwrap_or_default();
            Some(PreviewChat {
                id,
                name,
                project: project_from_head(&path),
                index_only: false,
                archived: false,
                profiles: vec![root.to_string_lossy().into_owned()],
            })
        })
        .collect();
    // IDEs may retain the name after the local rollout is evicted. The ID
    // remains usable, but there is no reliable project path in this index.
    let mut remaining: Vec<_> = names.into_iter().collect();
    remaining.sort_unstable_by_key(|(_, (order, _))| std::cmp::Reverse(*order));
    chats.extend(remaining.into_iter().map(|(id, (_, name))| PreviewChat {
        id,
        name,
        project: None,
        index_only: true,
        archived: false,
        profiles: vec![root.to_string_lossy().into_owned()],
    }));
    if let Some(db) = project_database(root) {
        if let Ok(mut stmt) = db.prepare(PROJECT_QUERY) {
            for chat in &mut chats {
                if let Some((cwd, archived)) = stored_metadata(&mut stmt, &chat.id) {
                    chat.project = chat.project.take().or(cwd);
                    chat.archived = archived;
                }
            }
        }
    }
    // Older clients may have an archive directory but no compatible database.
    // Only match already indexed chats; never enumerate unlisted conversations.
    if let Ok(files) = fs::read_dir(root.join("archived_sessions")) {
        let mut indexed: std::collections::HashMap<_, _> = chats
            .iter_mut()
            .filter(|chat| chat.index_only)
            .map(|chat| (chat.id.clone(), chat))
            .collect();
        for entry in files.flatten() {
            let path = entry.path();
            if !is_archive(&entry) {
                continue;
            }
            if let Some(chat) = rollout_id(&path).and_then(|id| indexed.get_mut(id)) {
                chat.archived = true;
                chat.index_only = false;
                if chat.project.is_none() {
                    chat.project = project_from_head(&path);
                }
            }
        }
    }
    chats
}

fn merge_profiles(mut copies: Vec<PreviewChat>) -> PreviewChat {
    // Prefer a live name and path. An archive cannot supply a missing live path.
    copies.sort_by_key(|chat| (chat.archived, chat.index_only));
    let mut chat = copies.remove(0);
    chat.project = unique_project(
        chat.project.take().into_iter().chain(
            copies
                .iter_mut()
                .filter(|other| other.archived == chat.archived)
                .filter_map(|other| other.project.take()),
        ),
    );
    for other in copies {
        if chat.name.is_empty() {
            chat.name = other.name;
        }
        chat.profiles.extend(other.profiles);
    }
    chat
}

#[tauri::command]
pub async fn list_preview_chats(extra_homes: Vec<String>) -> Result<PreviewDiscovery, String> {
    tokio::task::spawn_blocking(move || {
        let mut positions = std::collections::HashMap::<String, usize>::new();
        let mut groups = Vec::<Vec<PreviewChat>>::new();
        let mut result = PreviewDiscovery::default();
        let roots = preview_roots(&extra_homes, &mut result);
        result.profiles = roots
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        for chat in roots
            .iter()
            .flat_map(|root| preview_chats(root, &mut result.unreadable))
        {
            let pos = positions.entry(chat.id.clone()).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[*pos].push(chat);
        }
        let mut chats: Vec<_> = groups.into_iter().map(merge_profiles).collect();
        chats.sort_by_key(|chat| (chat.archived, chat.index_only));
        result.chats = chats;
        result
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn copied_threads_never_inherit_an_archived_or_ambiguous_project() {
        let copy = |archived, project: Option<&str>| PreviewChat {
            id: "shared".into(),
            name: if archived { "old" } else { "live" }.into(),
            project: project.map(str::to_owned),
            index_only: !archived,
            archived,
            profiles: vec![if archived { "backup" } else { "current" }.into()],
        };
        for reverse in [false, true] {
            let mut rows = vec![copy(true, Some("/old")), copy(false, None)];
            if reverse {
                rows.reverse();
            }
            let merged = merge_profiles(rows);
            assert!(merged.index_only && !merged.archived);
            assert_eq!(merged.name, "live");
            assert_eq!(merged.project, None);
            assert_eq!(merged.profiles.len(), 2);
        }
        let live = || copy(false, Some("/live"));
        let archived = copy(true, Some("/old"));
        let merged = merge_profiles(vec![archived, live(), live()]);
        assert_eq!(merged.project.as_deref(), Some("/live"));
        let other = copy(false, Some("/other"));
        assert!(merge_profiles(vec![live(), other, live()])
            .project
            .is_none());
    }

    #[test]
    fn local_state_supplies_only_metadata_for_known_ids() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let db_path = root.join("state_5.sqlite");
        assert!(project_database(&root).is_none());
        assert!(!db_path.exists());
        let active = uuid::Uuid::new_v4().to_string();
        let archived = uuid::Uuid::new_v4().to_string();
        let hidden = uuid::Uuid::new_v4().to_string();
        fs::write(
            root.join("session_index.jsonl"),
            [&active, &archived]
                .map(|id| json!({"id": id, "thread_name":"same"}).to_string())
                .join("\n"),
        )
        .unwrap();
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, archived INTEGER);")
            .unwrap();
        for id in [&active, &archived, &hidden] {
            db.execute(
                "INSERT INTO threads VALUES (?1, '/demo/project', ?2)",
                rusqlite::params![id, id == &archived],
            )
            .unwrap();
        }
        let bytes = fs::read(&db_path).unwrap();
        assert_eq!(
            active_project(&root, &active).as_deref(),
            Some("/demo/project")
        );
        assert_eq!(active_project(&root, &archived), None);
        let stale = root.join("sessions/2026/01/01");
        fs::create_dir_all(&stale).unwrap();
        let file = stale.join(format!("rollout-stamp-{archived}.jsonl"));
        let meta = json!({"type":"session_meta","payload":{"id":archived,"cwd":"old-project"}});
        fs::write(&file, meta.to_string()).unwrap();
        assert_eq!(active_project(&root, &archived), None);
        fs::remove_file(file).unwrap();
        let rows = preview_chats(&root, &mut false);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .find(|c| c.id == active)
                .unwrap()
                .project
                .as_deref(),
            Some("/demo/project")
        );
        let archived_chat = rows.iter().find(|c| c.id == archived).unwrap();
        assert!(archived_chat.archived);
        assert_eq!(archived_chat.project.as_deref(), Some("/demo/project"));
        assert!(!rows.iter().find(|c| c.id == active).unwrap().archived);
        assert!(project_database(&root)
            .unwrap()
            .execute("DELETE FROM threads", [])
            .is_err());
        assert_eq!(fs::read(&db_path).unwrap(), bytes);
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(preview_chats(&root, &mut false)
            .iter()
            .all(|c| c.project.is_none()));
        drop(db);
        fs::write(root.join("state_10.sqlite"), "broken").unwrap();
        let dir = root.join("archived_sessions");
        fs::create_dir_all(&dir).unwrap();
        let meta = json!({"type":"session_meta","payload":{"id":archived,"cwd":"old-project"}});
        fs::write(
            dir.join(format!("rollout-stamp-{archived}.jsonl")),
            meta.to_string(),
        )
        .unwrap();
        let fallback = preview_chats(&root, &mut false);
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback.iter().filter(|c| c.archived).count(), 1);
        assert_eq!(
            fallback
                .iter()
                .find(|c| c.archived)
                .unwrap()
                .project
                .as_deref(),
            Some("old-project")
        );
        assert!(project_database(&root).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_sandbox_profiles_do_not_depend_on_client_names() {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let flatpak = home.join(".var/app/demo.editor/.codex");
        let snap = home.join("snap/another-client/common/.codex");
        let other = home.join(".var/app/unrelated/.codex");
        fs::create_dir_all(flatpak.join("sessions")).unwrap();
        fs::create_dir_all(&snap).unwrap();
        fs::write(snap.join("session_index.jsonl"), "").unwrap();
        fs::create_dir_all(&other).unwrap();
        let roots = linux_profile_dirs(&home);
        assert!(roots.contains(&flatpak) && roots.contains(&snap) && !roots.contains(&other));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn index_only_chats_keep_distinct_ids_and_latest_names() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let a = uuid::Uuid::new_v4().to_string();
        let b = uuid::Uuid::new_v4().to_string();
        let rows = [
            json!({"id":a,"thread_name":"old"}),
            json!({"id":b,"thread_name":"设置"}),
            json!({"id":"invalid","thread_name":"ignored"}),
            json!({"id":a,"thread_name":"设置"}),
        ];
        let lines = rows
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join("session_index.jsonl"), lines).unwrap();
        let mut unreadable = false;
        let found = preview_chats(&root, &mut unreadable);
        assert!(unreadable);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, a);
        assert_eq!(found[1].id, b);
        assert!(found
            .iter()
            .all(|c| c.index_only && c.name == "设置" && c.project.is_none()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovers_separate_profiles_by_id_without_reading_message_content() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let id = uuid::Uuid::new_v4().to_string();
        let dir = root.join("sessions/2025/03/04");
        fs::create_dir_all(&dir).unwrap();
        let metadata = json!({"type":"session_meta","payload":{"id":id,"cwd":"workspace"}});
        fs::write(
            dir.join(format!("rollout-stamp-{id}.jsonl")),
            format!("{metadata}\nthis must not appear in the picker"),
        )
        .unwrap();
        let old = json!({"id":id,"thread_name":"old name"});
        let new = json!({"id":id,"thread_name":"new name"});
        fs::write(
            root.join("session_index.jsonl"),
            format!("{old}\nmalformed\n{new}\n"),
        )
        .unwrap();
        let mut unreadable = false;
        let rows = preview_chats(&root, &mut unreadable);
        assert!(unreadable);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].name, "new name");
        assert_eq!(rows[0].project.as_deref(), Some("workspace"));
        assert!(!serde_json::to_string(&rows)
            .unwrap()
            .contains("must not appear"));
        fs::remove_dir_all(root).unwrap();
    }
}
