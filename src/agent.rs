use crate::job::Job;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_OUTPUT: usize = 6000;
const SKIP: [&str; 8] = [".git", "node_modules", ".venv", "__pycache__", "dist", "build", "target", ".next"];
const TOOLS: [&str; 6] = ["list_files", "read_file", "search", "edit_file", "write_file", "run_command"];

pub fn tools() -> Value {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({ "type": "function", "function": { "name": name, "description": description,
            "parameters": { "type": "object", "properties": properties, "required": required } } })
    };
    let text = |description: &str| json!({ "type": "string", "description": description });
    json!([
        tool("list_files", "List files in the project, recursively.", json!({ "path": text("Folder relative to the project, \".\" for all") }), &["path"]),
        tool("read_file", "Read a text file.", json!({ "path": text("File path relative to the project"), "start_line": { "type": "integer", "description": "First line to read, default 1" } }), &["path"]),
        tool("search", "Find lines containing exact text in project files.", json!({ "text": text("Text to find") }), &["text"]),
        tool("edit_file", "Replace one exact piece of text in an existing file. Read the file first.", json!({ "path": text("File path"), "old_text": text("Exact text that occurs once"), "new_text": text("Replacement") }), &["path", "old_text", "new_text"]),
        tool("write_file", "Create a new file, or replace a whole file.", json!({ "path": text("File path"), "content": text("Full file content") }), &["path", "content"]),
        tool("run_command", "Run a PowerShell command in the project folder.", json!({ "command": text("Command") }), &["command"]),
    ])
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_OUTPUT) {
        Some((end, _)) => format!("{}\n[output cut here]", &text[..end]),
        None => text.to_string(),
    }
}

fn arg<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args[name].as_str().with_context(|| format!("{name} is required"))
}

/// Resolves links too, so a junction inside the project cannot lead outside it.
fn inside(project: &Path, path: &str) -> Result<PathBuf> {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let outside = || anyhow!("Path is outside the project");
    if path.is_empty() {
        bail!("A path is required");
    }
    let mut base = std::path::absolute(project.join(path))?;
    // Checked before touching the disk: merely opening a \\server\share path sends Windows credentials.
    if !lower(&base).starts_with(lower(&std::path::absolute(project)?)) {
        return Err(outside());
    }
    let mut rest = Vec::new();
    while !base.exists() {
        if base.symlink_metadata().is_ok() {
            bail!("Path is a broken link");
        }
        rest.push(base.file_name().ok_or_else(outside)?.to_owned());
        base.pop();
    }
    let mut full = fs::canonicalize(base)?;
    full.extend(rest.iter().rev());
    if !full.starts_with(fs::canonicalize(project)?) {
        return Err(outside());
    }
    Ok(full)
}

fn relative(project: &Path, file: &Path) -> String {
    let root = fs::canonicalize(project).unwrap_or_default();
    file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/")
}

fn read_text(file: &Path) -> Result<String> {
    let text = String::from_utf8(fs::read(file)?).ok().filter(|t| !t.contains('\0'));
    text.context("Not a UTF-8 text file")
}

/// Calls `visit` for each file until it returns false. Links are not followed.
fn walk(dir: &Path, visit: &mut dyn FnMut(&Path) -> bool) -> Result<bool> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else { continue };
        if SKIP.iter().any(|s| entry.file_name() == *s) {
            continue;
        }
        // One unreadable folder should not end the whole walk.
        if (kind.is_dir() && !walk(&entry.path(), visit).unwrap_or(true)) || (kind.is_file() && !visit(&entry.path())) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The tools that only look, and so need no approval.
fn look(name: &str, args: &Value, project: &Path) -> Result<String> {
    let mut found = Vec::new();
    match name {
        "list_files" => {
            let dir = inside(project, args["path"].as_str().unwrap_or("."))?;
            let all = walk(&dir, &mut |f| {
                found.push(relative(project, f));
                found.len() < 300
            })?;
            if !all {
                found.push("[more files not shown]".into());
            }
            Ok(if found.is_empty() { "The folder is empty".into() } else { clip(&found.join("\n")) })
        }
        "read_file" => {
            let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
            let text = read_text(&inside(project, arg(args, "path")?)?)?;
            let lines: Vec<_> = text.lines().skip(start - 1).collect();
            Ok(if lines.is_empty() { "No text there".into() } else { clip(&lines.join("\n")) })
        }
        "search" => {
            let wanted = arg(args, "text")?;
            if wanted.is_empty() {
                bail!("text is required");
            }
            walk(&inside(project, ".")?, &mut |f| {
                if f.metadata().is_ok_and(|m| m.len() < 1_000_000)
                    && let Ok(text) = read_text(f)
                {
                    for (i, line) in text.lines().enumerate().filter(|(_, l)| l.contains(wanted)) {
                        let line: String = line.trim().chars().take(200).collect();
                        found.push(format!("{}:{}: {line}", relative(project, f), i + 1));
                    }
                }
                found.len() < 60
            })?;
            found.truncate(60);
            Ok(if found.is_empty() { "No matches".into() } else { clip(&found.join("\n")) })
        }
        _ => bail!("Unknown tool {name}"),
    }
}

struct Change {
    file: PathBuf,
    before: Option<String>,
    after: String,
}

impl Change {
    fn new(name: &str, args: &Value, project: &Path) -> Result<Change> {
        let file = inside(project, arg(args, "path")?)?;
        let before = file.exists().then(|| read_text(&file)).transpose()?;
        let crlf = before.as_ref().is_some_and(|b| b.contains("\r\n"));
        let eol = |s: &str| if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_string() };
        let after = if name == "write_file" {
            eol(arg(args, "content")?)
        } else {
            let text = before.as_ref().context("File does not exist")?;
            let old = eol(arg(args, "old_text")?);
            let count = if old.is_empty() { 0 } else { text.matches(&old).count() };
            if count != 1 {
                bail!("old_text occurs {count} times; it must occur exactly once");
            }
            text.replacen(&old, &eol(arg(args, "new_text")?), 1)
        };
        if before.as_ref() == Some(&after) {
            bail!("This would not change the file");
        }
        Ok(Change { file, before, after })
    }

    fn view(&self, project: &Path) -> Value {
        let diff = TextDiff::from_lines(self.before.as_deref().unwrap_or(""), &self.after);
        let (mut lines, mut added, mut removed) = (Vec::new(), 0, 0);
        for (i, group) in diff.grouped_ops(3).iter().enumerate() {
            if i > 0 {
                lines.push(json!(["gap"]));
            }
            for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
                let (tag, number) = match change.tag() {
                    ChangeTag::Equal => ("", change.new_index()),
                    ChangeTag::Insert => { added += 1; ("add", change.new_index()) }
                    ChangeTag::Delete => { removed += 1; ("cut", change.old_index()) }
                };
                lines.push(json!([tag, number.unwrap_or(0) + 1, change.value().trim_end_matches(['\r', '\n'])]));
            }
        }
        json!({ "path": relative(project, &self.file), "isNew": self.before.is_none(), "added": added, "removed": removed, "lines": lines })
    }

    fn save(&self, project: &Path, path: &str) -> Result<()> {
        let now = self.file.exists().then(|| read_text(&self.file)).transpose()?;
        if inside(project, path)? != self.file || now != self.before {
            bail!("The file changed while waiting for approval. Read it again.");
        }
        fs::create_dir_all(self.file.parent().context("No parent folder")?)?;
        Ok(fs::write(&self.file, &self.after)?)
    }
}

fn collect(mut from: impl AsyncRead + Unpin + Send + 'static, into: Arc<Mutex<Vec<u8>>>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            let mut out = into.lock().unwrap();
            if out.len() < MAX_OUTPUT * 4 {
                out.extend(&buf[..n]);
            }
        }
    })
}

/// Dropping this future, as Stop does, ends the command and everything it started.
async fn run_command(command: &str, project: &Path, limit: Duration) -> Result<String> {
    let mut child = tokio::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8\n{command}"))
        .current_dir(project)
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let job = Job::holding(&child)?;
    let out = Arc::new(Mutex::new(Vec::new()));
    let readers = [collect(child.stdout.take().unwrap(), out.clone()), collect(child.stderr.take().unwrap(), out.clone())];
    let ending = match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => {
            // A program left running in the background may hold the pipes open, so don't wait for them long.
            let _ = tokio::time::timeout(Duration::from_millis(500), futures_util::future::join_all(readers)).await;
            job.release();
            format!("[exit code {}]", status?.code().unwrap_or(-1))
        }
        Err(_) => format!("[stopped after {} seconds]", limit.as_secs()),
    };
    let text = clip(&String::from_utf8_lossy(&out.lock().unwrap()));
    Ok(format!("{}\n{ending}", text.trim_end()))
}

/// Returns fields for the transcript: `content`, and `view` when there was something to approve.
pub async fn run_tool(name: &str, args: Value, project: &Path, approve: impl AsyncFnOnce(&Value) -> bool) -> Result<Value> {
    let declined = |mut view: Value| {
        view["declined"] = json!(true);
        json!({ "content": "The user declined this. Ask what they would prefer.", "view": view })
    };
    match name {
        "run_command" => {
            let command = arg(&args, "command")?;
            if command.trim().is_empty() {
                bail!("command is required");
            }
            let view = json!({ "command": command });
            if !approve(&view).await {
                return Ok(declined(view));
            }
            Ok(json!({ "content": run_command(command, project, Duration::from_secs(120)).await?, "view": view }))
        }
        "write_file" | "edit_file" => {
            let change = Change::new(name, &args, project)?;
            let view = change.view(project);
            if !approve(&view).await {
                return Ok(declined(view));
            }
            change.save(project, arg(&args, "path")?)?;
            Ok(json!({ "content": format!("Saved {}", view["path"].as_str().unwrap_or("")), "view": view }))
        }
        _ => {
            let (name, project) = (name.to_string(), project.to_path_buf());
            let content = tokio::task::spawn_blocking(move || look(&name, &args, &project)).await??;
            Ok(json!({ "content": content }))
        }
    }
}

/// Sketch writes its tool calls as JSON text instead of using the tool-call format.
pub fn text_calls(content: &str) -> Vec<Value> {
    let mut starts: Vec<usize> = ["```json", "```", "<tool_call>"]
        .iter()
        .flat_map(|mark| content.match_indices(mark).map(|(i, m)| i + m.len()))
        .collect();
    starts.push(0);
    starts.sort();
    let (mut calls, mut end) = (Vec::new(), 0);
    for start in starts {
        if start < end {
            continue;
        }
        // Parsing from the start of the block, not up to its closing fence, allows fences inside file contents.
        let mut stream = serde_json::Deserializer::from_str(&content[start..]).into_iter::<Value>();
        let Some(Ok(value)) = stream.next() else { continue };
        let used = start + stream.byte_offset();
        let items = match value {
            Value::Array(items) => items,
            one => vec![one],
        };
        for item in items {
            if item["arguments"].is_object() && item["name"].as_str().is_some_and(|n| TOOLS.contains(&n)) {
                end = used;
                calls.push(json!({ "id": uuid::Uuid::new_v4().to_string(), "type": "function",
                    "function": { "name": item["name"], "arguments": item["arguments"].to_string() } }));
            }
        }
    }
    calls
}

/// A chat template rejects tool calls without results, which is what stopping or a crash leaves behind.
pub fn close_calls(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i < messages.len() {
        let ids: Vec<Value> = messages[i]["tool_calls"].as_array().into_iter().flatten().map(|c| c["id"].clone()).collect();
        i += 1;
        for id in ids {
            if messages.get(i).is_none_or(|m| m["tool_call_id"] != id) {
                messages.insert(i, json!({ "role": "tool", "tool_call_id": id, "content": "Stopped by the user.", "failed": true }));
            }
            i += 1;
        }
    }
}

/// Drops the oldest turns, then the oldest tool output, until the history fits the model's context.
// ponytail: budgets by characters, about 3 per token; ask the server's /tokenize if long threads hit the limit.
pub fn fit(messages: &[Value], budget: usize) -> Vec<Value> {
    let mut out: Vec<Value> = messages
        .iter()
        .map(|m| {
            let keep = ["role", "content", "tool_calls", "tool_call_id"];
            keep.iter().filter_map(|k| m.get(*k).map(|v| (k.to_string(), v.clone()))).collect::<serde_json::Map<_, _>>().into()
        })
        .collect();
    let size = |m: &Value| m.to_string().chars().count();
    let mut total: usize = out.iter().map(size).sum();
    while total > budget {
        let Some(next) = out.iter().skip(1).position(|m| m["role"] == "user") else { break };
        total -= out.drain(..=next).map(|m| size(&m)).sum::<usize>();
    }
    let last = out.len().saturating_sub(1);
    for message in &mut out[..last] {
        if total <= budget {
            break;
        }
        if message["role"] == "tool" {
            total -= size(message);
            message["content"] = json!("[older output removed]");
            total += size(message);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Project(PathBuf);
    impl Project {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("lagentic-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            Project(dir)
        }
        async fn run(&self, name: &str, args: Value, ok: bool) -> Result<Value> {
            run_tool(name, args, &self.0, async |_| ok).await
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn paths_cannot_leave_the_project() {
        let p = Project::new();
        for path in ["..", "../x", "a/../../x", "C:\\Windows\\win.ini", "\\\\localhost\\c$\\x", "\\Windows", "NUL"] {
            assert!(inside(&p.0, path).is_err(), "{path}");
        }
        let link = p.0.join("link");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(std::env::temp_dir()).output().unwrap();
        assert!(made.status.success());
        assert!(inside(&p.0, "link/x").is_err());
        fs::remove_dir(link).unwrap();
        assert!(inside(&p.0, "new/deep/..file").is_ok());
    }

    #[tokio::test]
    async fn only_approved_changes_are_written() {
        let p = Project::new();
        let file = p.0.join("a.txt");
        p.run("write_file", json!({ "path": "a.txt", "content": "one\r\ntwo\r\n" }), false).await.unwrap();
        assert!(!file.exists());
        p.run("write_file", json!({ "path": "a.txt", "content": "one\r\ntwo\r\n" }), true).await.unwrap();
        let done = p.run("edit_file", json!({ "path": "a.txt", "old_text": "one\ntwo", "new_text": "one\nthree" }), true).await.unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\r\nthree\r\n");
        assert_eq!(done["view"]["lines"], json!([["", 1, "one"], ["cut", 2, "two"], ["add", 2, "three"]]));
        assert!(p.run("edit_file", json!({ "path": "a.txt", "old_text": "e", "new_text": "" }), true).await.is_err());
    }

    #[tokio::test]
    async fn a_file_changed_during_approval_is_kept() {
        let p = Project::new();
        let file = p.0.join("b.txt");
        fs::write(&file, "old").unwrap();
        let result = run_tool("write_file", json!({ "path": "b.txt", "content": "new" }), &p.0, async |_| {
            fs::write(&file, "user edit").unwrap();
            true
        });
        assert!(result.await.is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "user edit");
    }

    #[tokio::test]
    async fn commands_need_approval_and_can_be_stopped() {
        let p = Project::new();
        let no = p.run("run_command", json!({ "command": "echo hi" }), false).await.unwrap();
        assert!(no["content"].as_str().unwrap().contains("declined"));
        let yes = p.run("run_command", json!({ "command": "echo \"h\u{e9}llo\"; exit 3" }), true).await.unwrap();
        assert_eq!(yes["content"], "h\u{e9}llo\n[exit code 3]");
        let slow = "powershell -NoProfile -Command \"Start-Sleep 4; 'x' > late.txt\"";
        assert!(run_command(slow, &p.0, Duration::from_secs(2)).await.unwrap().contains("stopped after"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!p.0.join("late.txt").exists(), "the nested process must be stopped too");
    }

    #[test]
    fn tool_calls_written_as_text_are_found() {
        let one = text_calls("Sure:\n```json\n{\"name\":\"write_file\",\"arguments\":{\"path\":\"a.md\",\"content\":\"```js\\n1\\n```\"}}\n```");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["function"]["name"], "write_file");
        assert_eq!(text_calls("{\"name\":\"search\",\"arguments\":{\"text\":\"a\"}}").len(), 1);
        assert!(text_calls("```json\n{\"name\":\"my-package\",\"arguments\":{}}\n```").is_empty());
        assert!(text_calls("Plain words, no calls.").is_empty());
    }

    #[test]
    fn history_stays_valid_and_fits() {
        let call = json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": "1" }, { "id": "2" }] });
        let mut messages = vec![call, json!({ "role": "tool", "tool_call_id": "1", "content": "ok" }), json!({ "role": "user", "content": "now" })];
        close_calls(&mut messages);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["tool_call_id"], "2");
        let old = json!({ "role": "user", "content": "x".repeat(20000) });
        assert_eq!(fit(&[old, json!({ "role": "user", "content": "now", "extra": 1 })], 16000), vec![json!({ "role": "user", "content": "now" })]);
    }
}
