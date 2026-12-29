#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent;
mod job;
mod models;

use anyhow::{Context, Result, bail};
use models::{DATA, Model, Server, Settings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{Notify, oneshot};

const MAX_STEPS: usize = 25;
const IDLE: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Serialize, Deserialize)]
struct Thread {
    id: String,
    title: String,
    project: Option<String>,
    model: String,
    updated: u64,
    messages: Vec<Value>,
}

// When locks are held together, they are taken in the order listed here.
#[derive(Default)]
struct Store {
    run: Mutex<Option<(String, Arc<Notify>)>>,
    threads: Mutex<Vec<Thread>>,
    models: Mutex<Vec<Model>>,
    settings: Mutex<Settings>,
    server: Mutex<Option<Server>>,
    download: Mutex<Option<Arc<Notify>>>,
    approval: Mutex<Option<(String, oneshot::Sender<bool>)>>,
    partial: Mutex<String>,
}

type Answer<T> = std::result::Result<T, String>;
fn answer<T>(result: Result<T>) -> Answer<T> {
    result.map_err(|e| format!("{e:#}"))
}

fn emit(app: &AppHandle, kind: &str, mut data: Value) {
    data["type"] = json!(kind);
    let _ = app.emit("event", data);
}

fn save(threads: &[Thread]) -> Result<()> {
    let tmp = DATA.join("threads.json.tmp");
    fs::create_dir_all(&*DATA)?;
    fs::write(&tmp, serde_json::to_vec(threads)?)?;
    fs::rename(tmp, DATA.join("threads.json")).context("Could not save the thread")
}

fn load_threads() -> Result<Vec<Thread>> {
    let file = DATA.join("threads.json");
    if !file.exists() {
        return Ok(vec![]);
    }
    serde_json::from_slice(&fs::read(&file)?).or_else(|_| {
        // Set aside, not overwritten, so nothing is lost.
        fs::rename(&file, DATA.join("threads-unreadable.json"))?;
        Ok(vec![])
    })
}

/// Changes a thread, saves it and shows it.
fn update(app: &AppHandle, id: &str, change: impl FnOnce(&mut Thread)) -> Result<()> {
    let store = app.state::<Store>();
    let mut threads = store.threads.lock().unwrap();
    let thread = threads.iter_mut().find(|t| t.id == id).context("Thread not found")?;
    change(thread);
    thread.updated = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis() as u64;
    emit(app, "thread", json!({ "thread": thread }));
    save(&threads)
}

fn push(app: &AppHandle, id: &str, message: Value) -> Result<()> {
    update(app, id, |t| t.messages.push(message))
}

fn set_server(app: &AppHandle, server: Option<Server>) {
    emit(app, "memory", json!({ "id": server.as_ref().map(|s| &s.id) }));
    *app.state::<Store>().server.lock().unwrap() = server;
}

fn prompt(name: &str, project: bool) -> String {
    let work = if project {
        "You work in the user's project folder. Use tools to look at files before you answer questions about them, and to make changes. \
         Paths are relative to the project, such as \"src/app.js\"; \".\" is the project itself. Prefer edit_file for small changes. \
         When the work is done, say in a sentence or two what changed."
    } else {
        "No project folder is open, so you cannot read or change files. If the user wants that, ask them to start a new thread and choose a folder."
    };
    format!("You are {name}, a coding assistant from Rook AI, running locally in Lagentic on Windows. Be brief and direct. Never claim to have done something you did not do. {work}")
}

async fn turn(app: &AppHandle, id: &str) -> Result<()> {
    let store = app.state::<Store>();
    let status = |text: &str| emit(app, "status", json!({ "text": text }));
    let (model, project) = {
        let threads = store.threads.lock().unwrap();
        let thread = threads.iter().find(|t| t.id == id).context("Thread not found")?;
        (thread.model.clone(), thread.project.clone())
    };
    let model = store.models.lock().unwrap().iter().find(|m| m.id == model).cloned().context("Model not found")?;

    let ready = store.server.lock().unwrap().as_mut().is_some_and(|s| s.id == model.id && s.alive());
    if !ready {
        set_server(app, None); // first, so two models are never in memory together
        let server = Server::start(&model, status).await?;
        set_server(app, Some(server));
    }
    let link = store.server.lock().unwrap().as_ref().context("The model stopped")?.link.clone();

    for _ in 0..MAX_STEPS {
        status("Thinking");
        let mut messages = vec![json!({ "role": "system", "content": prompt(&model.name, project.is_some()) })];
        {
            let threads = store.threads.lock().unwrap();
            messages.extend(agent::fit(&threads.iter().find(|t| t.id == id).context("Thread not found")?.messages, 16000));
        }
        let mut body = json!({ "messages": messages, "max_tokens": 2048, "temperature": 0.2 });
        if project.is_some() {
            body["tools"] = agent::tools();
        }
        let mut reply = models::chat(&link, body, |text| {
            store.partial.lock().unwrap().push_str(text);
            emit(app, "delta", json!({ "text": text }));
        })
        .await?;
        store.partial.lock().unwrap().clear();
        if let Some(speed) = reply.speed {
            emit(app, "speed", json!({ "speed": speed }));
        }
        if reply.calls.is_empty() && project.is_some() {
            reply.calls = agent::text_calls(&reply.content);
            if !reply.calls.is_empty() {
                reply.content.clear();
            }
        }
        let Some(project) = project.as_ref().filter(|_| !reply.calls.is_empty()) else {
            return push(app, id, json!({ "role": "assistant", "content": reply.content }));
        };
        // Arguments cut off by the length limit are not JSON, and the chat template would reject them later.
        let mut calls = Vec::new();
        for call in &mut reply.calls {
            let args: Option<Value> = serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("")).ok().filter(Value::is_object);
            if args.is_none() {
                call["function"]["arguments"] = json!("{}");
            }
            calls.push((call["id"].clone(), call["function"]["name"].as_str().unwrap_or("").to_string(), args));
        }
        push(app, id, json!({ "role": "assistant", "content": reply.content, "tool_calls": reply.calls }))?;
        for (call_id, tool, args) in calls {
            let approve = async |view: &Value| {
                let (sender, receiver) = oneshot::channel();
                let approval = uuid::Uuid::new_v4().to_string();
                *store.approval.lock().unwrap() = Some((approval.clone(), sender));
                emit(app, "approval", json!({ "id": approval, "view": view }));
                receiver.await.unwrap_or(false)
            };
            let result = match args {
                Some(args) => agent::run_tool(&tool, args, Path::new(project), approve).await,
                None => Err(anyhow::anyhow!("The arguments were not valid JSON or were too long. Try a smaller change.")),
            };
            let mut message = result.unwrap_or_else(|e| json!({ "content": format!("Error: {e:#}"), "failed": true }));
            message["role"] = json!("tool");
            message["tool_call_id"] = call_id;
            push(app, id, message)?;
        }
    }
    bail!("Stopped after {MAX_STEPS} steps. Send a message to continue.")
}

async fn run(app: AppHandle, id: String, cancel: Arc<Notify>) {
    // Stopping drops the turn, and with it any request, command or half-loaded model.
    let mut result = tokio::select! {
        result = turn(&app, &id) => result,
        _ = cancel.notified() => Ok(()),
    };
    let store = app.state::<Store>();
    let partial = std::mem::take(&mut *store.partial.lock().unwrap());
    let tidy = update(&app, &id, |t| {
        if !partial.is_empty() {
            t.messages.push(json!({ "role": "assistant", "content": partial }));
        }
        agent::close_calls(&mut t.messages);
    });
    result = result.and(tidy);
    *store.approval.lock().unwrap() = None;
    if let Some(server) = store.server.lock().unwrap().as_mut() {
        server.used = Instant::now();
    }
    *store.run.lock().unwrap() = None;
    emit(&app, "running", json!({}));
    if let Err(e) = result {
        emit(&app, "error", json!({ "id": id, "text": format!("{e:#}") }));
    }

    tokio::time::sleep(IDLE).await;
    let running = store.run.lock().unwrap();
    let idle = store.server.lock().unwrap().as_ref().is_some_and(|s| s.used.elapsed() >= IDLE);
    if running.is_none() && idle {
        set_server(&app, None);
    }
}

#[tauri::command]
fn state(store: State<Store>) -> Value {
    json!({
        "running": store.run.lock().unwrap().as_ref().map(|r| &r.0),
        "threads": *store.threads.lock().unwrap(),
        "models": *store.models.lock().unwrap(),
        "settings": *store.settings.lock().unwrap(),
        "memory": store.server.lock().unwrap().as_ref().map(|s| &s.id),
    })
}

#[tauri::command]
async fn refresh(store: State<'_, Store>) -> Answer<Vec<Model>> {
    let models = answer(models::refresh().await)?;
    Ok(locate(&store, models))
}

/// Finds the model files with the current settings, and keeps the result.
fn locate(store: &Store, mut found: Vec<Model>) -> Vec<Model> {
    let mut models = store.models.lock().unwrap();
    let settings = store.settings.lock().unwrap();
    found.iter_mut().for_each(|m| m.locate(&settings));
    models.clone_from(&found);
    found
}

#[tauri::command]
fn set_settings(store: State<Store>, settings: Settings) -> Answer<Vec<Model>> {
    if store.run.lock().unwrap().is_some() || store.download.lock().unwrap().is_some() {
        return Err("Wait for the current work or download to finish first".into());
    }
    if !settings.folder.is_absolute() || settings.folders.values().any(|f| !f.is_absolute()) {
        return Err("Choose a full folder path".into());
    }
    // The window only edits the folders, so what a search found meanwhile is kept.
    change_settings(&store, |current| {
        (current.folder, current.separate, current.folders) = (settings.folder, settings.separate, settings.folders);
    })
}

fn change_settings(store: &Store, change: impl FnOnce(&mut Settings)) -> Answer<Vec<Model>> {
    {
        let mut current = store.settings.lock().unwrap();
        let mut next = current.clone();
        change(&mut next);
        answer(fs::create_dir_all(&*DATA).map_err(Into::into))?;
        answer(serde_json::to_vec_pretty(&next).map_err(Into::into).and_then(|s| Ok(fs::write(DATA.join("settings.json"), s)?)))?;
        *current = next;
    }
    let models = store.models.lock().unwrap().clone();
    Ok(locate(store, models))
}

/// Looks for missing models on this PC. Unless `again` is set, each model is only searched for once.
#[tauri::command]
async fn find_models(store: State<'_, Store>, again: bool) -> Answer<Vec<Model>> {
    let mut missing = store.models.lock().unwrap().clone();
    missing.retain(|m| !m.installed);
    if !again {
        let settings = store.settings.lock().unwrap();
        missing.retain(|m| !settings.searched.contains(&m.id));
    }
    if missing.is_empty() {
        return Ok(store.models.lock().unwrap().clone());
    }
    let ids: Vec<String> = missing.iter().map(|m| m.id.clone()).collect();
    let found = models::search_pc(missing).await;
    change_settings(&store, |s| {
        s.found.extend(found);
        s.searched.extend(ids);
    })
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    let (sender, receiver) = oneshot::channel();
    app.dialog().file().pick_folder(|folder| drop(sender.send(folder)));
    receiver.await.ok()?.map(|f| f.to_string())
}

#[tauri::command]
fn remove(store: State<Store>, id: String) -> Answer<()> {
    if store.run.lock().unwrap().as_ref().is_some_and(|r| r.0 == id) {
        return Err("Stop this thread before deleting it".into());
    }
    let mut threads = store.threads.lock().unwrap();
    threads.retain(|t| t.id != id);
    answer(save(&threads))
}

#[tauri::command]
async fn send(app: AppHandle, store: State<'_, Store>, id: Option<String>, text: String, model: String, project: Option<String>) -> Answer<String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Write a message first".into());
    }
    if !store.models.lock().unwrap().iter().any(|m| m.id == model && m.installed) {
        return Err("Download a model first".into());
    }
    let mut running = store.run.lock().unwrap();
    if running.is_some() {
        return Err("Another thread is still working".into());
    }
    let is_new = id.is_none();
    let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if is_new {
        if project.as_ref().is_some_and(|p| !Path::new(p).is_dir()) {
            return Err("That folder does not exist".into());
        }
        let title = text.lines().next().unwrap_or("").chars().take(120).collect();
        store.threads.lock().unwrap().push(Thread { id: id.clone(), title, project, model: model.clone(), updated: 0, messages: vec![] });
    }
    answer(update(&app, &id, |t| {
        t.model = model;
        agent::close_calls(&mut t.messages);
        t.messages.push(json!({ "role": "user", "content": text }));
    }))?;
    let cancel = Arc::new(Notify::new());
    *running = Some((id.clone(), cancel.clone()));
    emit(&app, "running", json!({ "id": id }));
    tauri::async_runtime::spawn(run(app.clone(), id.clone(), cancel));
    Ok(id)
}

#[tauri::command]
fn stop(store: State<Store>) {
    if let Some((_, cancel)) = &*store.run.lock().unwrap() {
        cancel.notify_one();
    }
}

#[tauri::command]
fn approve(store: State<Store>, id: String, ok: bool) {
    if let Some((_, sender)) = store.approval.lock().unwrap().take_if(|a| a.0 == id) {
        let _ = sender.send(ok);
    }
}

#[tauri::command]
async fn download(app: AppHandle, store: State<'_, Store>, id: String) -> Answer<()> {
    let model = store.models.lock().unwrap().iter().find(|m| m.id == id).cloned().ok_or("Model not found")?;
    let cancel = Arc::new(Notify::new());
    {
        let mut current = store.download.lock().unwrap();
        if current.is_some() {
            return Err("One download at a time".into());
        }
        *current = Some(cancel.clone());
    }
    let result = tokio::select! {
        result = models::download_model(&model, |done| emit(&app, "progress", json!({ "id": id, "done": done }))) => result.map(|_| true),
        _ = cancel.notified() => Ok(false),
    };
    *store.download.lock().unwrap() = None;
    if answer(result)? {
        store.models.lock().unwrap().iter_mut().filter(|m| m.id == id).for_each(|m| m.installed = true);
    }
    Ok(())
}

#[tauri::command]
fn cancel_download(store: State<Store>) {
    if let Some(cancel) = &*store.download.lock().unwrap() {
        cancel.notify_one();
    }
}

#[tauri::command]
fn free_memory(app: AppHandle, store: State<Store>) -> Answer<()> {
    let running = store.run.lock().unwrap();
    if running.is_some() {
        return Err("The model is still working. Stop it first.".into());
    }
    set_server(&app, None);
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(Store::default())
        .invoke_handler(tauri::generate_handler![state, refresh, pick_folder, set_settings, find_models, remove, send, stop, approve, download, cancel_download, free_memory])
        .setup(|app| {
            let store = app.state::<Store>();
            *store.threads.lock().unwrap() = load_threads()?;
            if let Ok(saved) = fs::read(DATA.join("settings.json")) {
                *store.settings.lock().unwrap() = serde_json::from_slice(&saved).unwrap_or_default();
            }
            locate(&store, models::saved().unwrap_or_default());
            WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                .title("Lagentic")
                .inner_size(1240.0, 800.0)
                .min_inner_size(760.0, 520.0)
                .center()
                .decorations(false)
                .background_color(tauri::window::Color(0x24, 0x48, 0x3d, 0xff))
                .data_directory(DATA.join("webview"))
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Lagentic could not start");
}
