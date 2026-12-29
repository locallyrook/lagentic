use crate::job::Job;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

// ponytail: Windows x64 only; add a per-platform build here to support others.
const RUNTIME_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b13799/llama-b13799-bin-win-vulkan-x64.zip";
const RUNTIME_SHA: &str = "beb10e8a3fc3319606796edf76b3d0798a97619b5e78a48014bd33037d1eec5b";
const OWNER: &str = "rookaifr";
const EXCLUDED: [&str; 2] = ["dropletto", "dropletto2"];

/// A `data` folder next to the exe makes the app portable. Otherwise data goes in the user's own folder.
pub static DATA: LazyLock<PathBuf> = LazyLock::new(|| {
    let exe = std::env::current_exe().expect("the exe has a path");
    let portable = exe.with_file_name("data");
    if portable.is_dir() { portable } else { PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("Windows sets LOCALAPPDATA")).join("ai.rook.lagentic") }
});

static WEB: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder().connect_timeout(Duration::from_secs(15)).read_timeout(Duration::from_secs(60)).build().expect("TLS is available")
});
// No proxy, so a system proxy never sees what is said to the local model.
static LOCAL: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().no_proxy().build().expect("TLS is available"));

#[derive(Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    file: String,
    /// Path inside the Hugging Face repo.
    #[serde(default)]
    path: String,
    size: u64,
    sha: String,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    pub installed: bool,
    /// The file in use, or where a download would go.
    #[serde(default)]
    pub location: PathBuf,
}

/// Where model files are kept.
#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    pub folder: PathBuf,
    /// Each model has its own folder: one from `folders`, or a subfolder of `folder` with the model's name.
    pub separate: bool,
    pub folders: HashMap<String, PathBuf>,
    /// Files that a search found elsewhere, used when the chosen folder does not have the model.
    #[serde(default)]
    pub found: HashMap<String, PathBuf>,
    /// Models already searched for, so that starting up does not search again.
    #[serde(default)]
    pub searched: HashSet<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { folder: DATA.join("models"), separate: false, folders: HashMap::new(), found: HashMap::new(), searched: HashSet::new() }
    }
}

impl Settings {
    fn folder_for(&self, model: &Model) -> PathBuf {
        match self.folders.get(&model.id) {
            _ if !self.separate => self.folder.clone(),
            Some(own) => own.clone(),
            None => self.folder.join(&model.name),
        }
    }
}

impl Model {
    /// The size tells it apart from another model, or an unfinished copy, with the same file name.
    fn is_at(&self, path: &Path) -> bool {
        path.metadata().is_ok_and(|m| m.is_file() && m.len() == self.size)
    }

    pub fn locate(&mut self, settings: &Settings) {
        self.location = settings.folder_for(self).join(&self.file);
        self.installed = self.is_at(&self.location);
        if let Some(found) = settings.found.get(&self.id).filter(|f| !self.installed && self.is_at(f)) {
            self.location = found.clone();
            self.installed = true;
        }
    }
}

fn drives() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const FIXED: u32 = 3; // leaves out network drives, USB sticks and discs
    ('A'..='Z')
        .map(|letter| format!("{letter}:\\"))
        // SAFETY: the string ends in a zero and outlives the call.
        .filter(|root| unsafe { GetDriveTypeW(root.encode_utf16().chain([0]).collect::<Vec<_>>().as_ptr()) } == FIXED)
        .map(PathBuf::from)
        .collect()
}

/// Looks for model files by name and size, nearest folders first, until all are found or time runs out.
fn search(wanted: &[Model], roots: Vec<PathBuf>, limit: Duration) -> HashMap<String, PathBuf> {
    const SKIP: [&str; 9] = ["windows", "program files", "program files (x86)", "programdata", "$recycle.bin", "system volume information", "node_modules", ".git", "winsxs"];
    let (start, mut found, mut queue) = (Instant::now(), HashMap::new(), VecDeque::from(roots));
    while let Some(dir) = queue.pop_front() {
        if found.len() == wanted.len() || start.elapsed() > limit {
            break;
        }
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let (Ok(kind), name) = (entry.file_type(), entry.file_name().to_string_lossy().to_lowercase()) else { continue };
            if kind.is_dir() {
                if !SKIP.contains(&name.as_str()) {
                    queue.push_back(entry.path());
                }
                continue;
            }
            for model in wanted {
                // Ollama names its files by checksum.
                if (name == model.file.to_lowercase() || name == format!("sha256-{}", model.sha)) && model.is_at(&entry.path()) {
                    found.entry(model.id.clone()).or_insert_with(|| entry.path());
                }
            }
        }
    }
    found
}

pub async fn search_pc(wanted: Vec<Model>) -> HashMap<String, PathBuf> {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // Its own thread, because background mode slows its disk use as well and lasts until it ends.
    std::thread::spawn(move || {
        // SAFETY: this only changes the priority of the current thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
        let _ = sender.send(search(&wanted, drives(), Duration::from_secs(90)));
    });
    receiver.await.unwrap_or_default()
}

pub fn usable(id: &str) -> bool {
    id.strip_prefix(OWNER).and_then(|r| r.strip_prefix('/')).is_some_and(|repo| {
        repo.starts_with(|c: char| c.is_ascii_alphanumeric())
            && repo.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && !EXCLUDED.contains(&repo.to_lowercase().as_str())
    })
}

async fn get_json(url: &str) -> Result<Value> {
    Ok(WEB.get(url).timeout(Duration::from_secs(15)).send().await?.error_for_status()?.json().await?)
}

async fn fetch_list() -> Result<Vec<Model>> {
    let repos = get_json(&format!("https://huggingface.co/api/models?author={OWNER}&full=true&limit=100")).await?;
    let mut models = Vec::new();
    for repo in repos.as_array().context("Unexpected answer from Hugging Face")? {
        let id = repo["id"].as_str().unwrap_or("");
        let has_gguf = repo["siblings"].as_array().is_some_and(|s| s.iter().any(|f| f["rfilename"].as_str().is_some_and(|n| n.ends_with(".gguf"))));
        if !usable(id) || !has_gguf {
            continue;
        }
        let tree = get_json(&format!("https://huggingface.co/api/models/{id}/tree/main")).await?;
        let gguf = |f: &&Value| f["lfs"].is_object() && f["path"].as_str().is_some_and(|p| p.ends_with(".gguf"));
        let Some(file) = tree.as_array().and_then(|t| t.iter().find(gguf)) else { continue };
        let path = file["path"].as_str().unwrap_or("");
        let short = id[OWNER.len() + 1..].split('-').next().unwrap_or("");
        let base = repo["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()?.strip_prefix("base_model:quantized:")).next();
        models.push(Model {
            id: id.into(),
            name: short[..1].to_uppercase() + &short[1..],
            file: path.rsplit('/').next().unwrap_or(path).into(),
            path: path.into(),
            size: file["size"].as_u64().unwrap_or(0),
            sha: file["lfs"]["oid"].as_str().unwrap_or("").into(),
            base: base.map(|b| b.rsplit('/').next().unwrap_or(b).trim_end_matches("-gguf").to_string()),
            installed: false,
            location: PathBuf::new(),
        });
    }
    Ok(models)
}

/// The list saved by the last `refresh`, for starting up without waiting for the network.
pub fn saved() -> Result<Vec<Model>> {
    let mut models: Vec<Model> = serde_json::from_slice(&fs::read(DATA.join("models.json"))?)?;
    models.retain(|m| usable(&m.id));
    models.sort_by_key(|m| m.size);
    Ok(models)
}

pub async fn refresh() -> Result<Vec<Model>> {
    match fetch_list().await {
        Ok(models) => {
            fs::create_dir_all(&*DATA)?;
            fs::write(DATA.join("models.json"), serde_json::to_vec(&models)?)?;
            saved()
        }
        Err(e) => saved().map_err(|_| e.context("Could not load the model list")),
    }
}

struct RemoveOnDrop(PathBuf);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The file only gets its final name after the checksum matches. Dropping the future removes the partial file.
async fn download(url: &str, sha: &str, dest: &Path, on_progress: impl Fn(f64)) -> Result<()> {
    let folder = dest.parent().context("No parent folder")?;
    // Never replaces a file: in a folder the user chose, it may be their only copy.
    let free = || if dest.exists() { bail!("There is already a different {} in {}. Move it, or choose another folder in Settings.", dest.file_name().unwrap_or_default().display(), folder.display()) } else { Ok(()) };
    free()?;
    fs::create_dir_all(folder).with_context(|| format!("Could not use the folder {}", folder.display()))?;
    let part = RemoveOnDrop(dest.with_added_extension("part"));
    let mut file = File::create(&part.0)?; // declared after `part`, so it is closed before the removal
    let response = WEB.get(url).send().await?.error_for_status()?;
    let total = response.content_length().unwrap_or(u64::MAX) as f64;
    let (mut hash, mut done, mut shown) = (Sha256::new(), 0, Instant::now());
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.context("The download was interrupted")?;
        hash.update(&chunk);
        file.write_all(&chunk)?;
        done += chunk.len();
        if shown.elapsed() > Duration::from_millis(250) {
            shown = Instant::now();
            on_progress(done as f64 / total);
        }
    }
    drop(file);
    if format!("{:x}", hash.finalize()) != sha {
        bail!("The download is damaged: its checksum does not match");
    }
    free()?;
    Ok(fs::rename(&part.0, dest)?)
}

pub async fn download_model(m: &Model, on_progress: impl Fn(f64)) -> Result<()> {
    let mut url = reqwest::Url::parse("https://huggingface.co")?;
    url.set_path(&format!("{}/resolve/main/{}", m.id, m.path));
    download(url.as_str(), &m.sha, &m.location, on_progress).await
}

async fn ensure_runtime() -> Result<PathBuf> {
    let dir = DATA.join("runtime");
    let server = dir.join("llama-server.exe");
    if !server.exists() {
        let (zip, tmp) = (DATA.join("runtime.zip"), DATA.join("runtime.part"));
        let _ = fs::remove_file(&zip); // left over if unpacking was interrupted
        download(RUNTIME_URL, RUNTIME_SHA, &zip, |_| {}).await.context("Could not download the local runtime")?;
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        // Windows' own tar reads zip files; Git's tar, often first on PATH, does not.
        let tar = Path::new(&std::env::var("SystemRoot")?).join("System32/tar.exe");
        let status = tokio::process::Command::new(tar).arg("-xf").arg(&zip).arg("-C").arg(&tmp).creation_flags(CREATE_NO_WINDOW).status().await?;
        if !status.success() {
            bail!("Could not unpack the local runtime");
        }
        fs::rename(tmp, dir)?;
        fs::remove_file(zip)?;
    }
    Ok(server)
}

pub struct Server {
    pub id: String,
    pub link: Link,
    pub used: Instant,
    child: tokio::process::Child,
    _job: Job,
}

#[derive(Clone)]
pub struct Link {
    url: String,
    key: String,
}

impl Server {
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Dropping this future stops the half-loaded model.
    pub async fn start(model: &Model, on_status: impl Fn(&str)) -> Result<Server> {
        if !usable(&model.id) {
            bail!("Lagentic only runs Rook AI models");
        }
        if !model.location.exists() {
            bail!("{} is gone. Check the folder in Settings.", model.location.display());
        }
        on_status("Setting up the local runtime");
        let exe = ensure_runtime().await?;
        on_status("Loading the model");
        let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let link = Link { url: format!("http://127.0.0.1:{port}"), key: uuid::Uuid::new_v4().to_string() };
        let mut child = tokio::process::Command::new(exe)
            .arg("-m")
            .arg(&model.location)
            .args(["-c", "8192", "-np", "1", "--jinja", "--reasoning", "off", "--offline", "--no-ui", "--host", "127.0.0.1", "--port", &port.to_string()])
            .env("LLAMA_API_KEY", &link.key)
            // Below normal priority keeps the rest of the PC responsive.
            .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let job = Job::holding(&child)?;
        let errors = Arc::new(Mutex::new(Vec::new()));
        let (mut lines, sink) = (BufReader::new(child.stderr.take().unwrap()).split(b'\n'), errors.clone());
        // Read for as long as it runs, or a full pipe would block the server.
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_segment().await {
                let line = String::from_utf8_lossy(&line).into_owned();
                let mut errors = sink.lock().unwrap();
                if line.contains(" E ") && errors.len() < 3 {
                    errors.push(line);
                }
            }
        });
        let mut server = Server { id: model.id.clone(), link, used: Instant::now(), child, _job: job };
        while server.used.elapsed() < Duration::from_secs(240) {
            if !server.alive() {
                bail!("The model could not start.\n{}", errors.lock().unwrap().join("\n"));
            }
            let health = LOCAL.get(format!("{}/health", server.link.url)).timeout(Duration::from_secs(2)).send().await;
            if health.is_ok_and(|r| r.status().is_success()) {
                return Ok(server);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        bail!("The model took more than 4 minutes to load")
    }
}

#[derive(Default)]
pub struct Reply {
    pub content: String,
    pub calls: Vec<Value>,
    pub speed: Option<f64>,
}

impl Reply {
    fn add(&mut self, data: &Value, on_text: &impl Fn(&str)) -> Result<()> {
        if !data["error"].is_null() {
            bail!("{}", data["error"]["message"].as_str().unwrap_or("The model failed"));
        }
        self.speed = data["timings"]["predicted_per_second"].as_f64().or(self.speed);
        let delta = &data["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.content += text;
            on_text(text);
        }
        for part in delta["tool_calls"].as_array().into_iter().flatten() {
            let i = part["index"].as_u64().unwrap_or(0) as usize;
            if i > self.calls.len() {
                bail!("The model sent a broken tool call");
            }
            if i == self.calls.len() {
                self.calls.push(json!({ "id": "", "type": "function", "function": { "name": "", "arguments": "" } }));
            }
            let call = &mut self.calls[i];
            if part["id"].is_string() {
                call["id"] = part["id"].clone();
            }
            for key in ["name", "arguments"] {
                if let Some(more) = part["function"][key].as_str() {
                    call["function"][key] = json!(format!("{}{more}", call["function"][key].as_str().unwrap_or("")));
                }
            }
        }
        Ok(())
    }
}

pub async fn chat(link: &Link, mut body: Value, on_text: impl Fn(&str)) -> Result<Reply> {
    body["stream"] = json!(true);
    let response = LOCAL.post(format!("{}/v1/chat/completions", link.url)).bearer_auth(&link.key).json(&body).send().await?;
    if !response.status().is_success() {
        let status = response.status();
        let error: Value = response.json().await.unwrap_or_default();
        bail!("{}", error["error"]["message"].as_str().unwrap_or(&format!("The model answered {status}")));
    }
    let (mut reply, mut buffer, mut stream) = (Reply::default(), Vec::new(), response.bytes_stream());
    while let Some(chunk) = stream.next().await {
        buffer.extend(chunk.context("The model stopped answering")?);
        // Only whole lines are decoded, so a character split between chunks stays intact.
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=end).collect();
            if let Some(data) = line.strip_prefix(b"data: ").filter(|d| !d.starts_with(b"[DONE]")) {
                reply.add(&serde_json::from_slice(data)?, &on_text)?;
            }
        }
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rook_ai_models_without_dropletto() {
        let ids = ["rookaifr/dropletto", "rookaifr/Dropletto2", "rookaifr/canvas", "someone/canvas", "rookaifr/../x", "rookaifr/a/b", "rookaifrx/canvas"];
        assert_eq!(ids.into_iter().filter(|id| usable(id)).collect::<Vec<_>>(), ["rookaifr/canvas"]);
    }

    #[test]
    fn models_are_found_in_either_layout() {
        let root = std::env::temp_dir().join(format!("lagentic-{}", uuid::Uuid::new_v4()));
        let mut model: Model = serde_json::from_value(json!({ "id": "rookaifr/etude", "name": "Etude", "file": "Etude.gguf", "size": 3, "sha": "" })).unwrap();
        let mut settings = Settings { folder: root.clone(), ..Default::default() };
        for (separate, own, expected) in [(false, None, root.clone()), (true, None, root.join("Etude")), (true, Some(root.join("mine")), root.join("mine"))] {
            settings.separate = separate;
            settings.folders = own.map(|f| ("rookaifr/etude".to_string(), f)).into_iter().collect();
            fs::create_dir_all(&expected).unwrap();
            fs::write(expected.join("Etude.gguf"), "wrong size").unwrap();
            model.locate(&settings);
            assert!(!model.installed);
            fs::write(expected.join("Etude.gguf"), "abc").unwrap();
            model.locate(&settings);
            assert!(model.installed);
            assert_eq!(model.location, expected.join("Etude.gguf"));
        }
        settings.folder = root.join("empty");
        settings.separate = false;
        fs::write(root.join("Etude.gguf"), "wrong size").unwrap();
        settings.found = search(&[model.clone()], vec![root.clone()], Duration::from_secs(5));
        model.locate(&settings);
        assert!(model.installed && model.location.starts_with(&root) && !model.location.starts_with(root.join("empty")));
        fs::remove_file(&model.location).unwrap();
        model.locate(&settings);
        assert!(!model.installed || model.location.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_download_never_replaces_a_file() {
        let file = std::env::temp_dir().join(format!("lagentic-{}.gguf", uuid::Uuid::new_v4()));
        fs::write(&file, "mine").unwrap();
        assert!(download("http://127.0.0.1:1", "", &file, |_| {}).await.unwrap_err().to_string().contains("already"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        fs::remove_file(file).unwrap();
    }

    /// Downloads about 40 MB. Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn the_real_list_and_runtime_download() {
        fs::create_dir_all(std::env::current_exe().unwrap().with_file_name("data")).unwrap();
        let _ = fs::remove_dir_all(DATA.join("runtime"));
        let models = refresh().await.unwrap();
        assert!(models.iter().any(|m| m.name == "Etude") && models.iter().all(|m| usable(&m.id) && m.sha.len() == 64));
        assert!(ensure_runtime().await.unwrap().exists());
        fs::remove_dir_all(&*DATA).unwrap();
    }

    #[test]
    fn streamed_tool_calls_are_joined() {
        let mut reply = Reply::default();
        for (id, name, arguments) in [(json!("1"), "read_file", "{\"path\""), (Value::Null, "", ":\"a\"}")] {
            let part = json!({ "index": 0, "id": id, "function": { "name": name, "arguments": arguments } });
            reply.add(&json!({ "choices": [{ "delta": { "tool_calls": [part] } }] }), &|_| {}).unwrap();
        }
        assert_eq!(reply.calls, [json!({ "id": "1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a\"}" } })]);
        assert!(reply.add(&json!({ "error": { "message": "no" } }), &|_| {}).is_err());
    }
}
