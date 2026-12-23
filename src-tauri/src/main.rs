#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use git2::*;
use serde_json::Value;
use std::{cell::RefCell, path::Path};
use tauri::{AppHandle, Emitter, Manager};

const LIMIT: u64 = 100 * 1024 * 1024;
type R<T> = Result<T, String>;
fn s<E: ToString>(e: E) -> String { e.to_string() }
fn entry() -> R<keyring::Entry> { keyring::Entry::new("git-day", "github").map_err(s) }
fn token() -> R<String> { entry()?.get_password().map_err(|_| "Chưa đăng nhập".into()) }
fn http() -> R<reqwest::Client> { reqwest::Client::builder().user_agent("git-day").build().map_err(s) }

async fn whoami(t: &str) -> R<String> {
    let r = http()?.get("https://api.github.com/user").bearer_auth(t).send().await.map_err(s)?;
    if !r.status().is_success() { return Err(format!("Token không hợp lệ ({})", r.status())); }
    let v: Value = r.json().await.map_err(s)?;
    Ok(v["login"].as_str().unwrap_or("?").into())
}

#[tauri::command]
async fn login(token: String) -> R<String> {
    let t = token.trim();
    let name = whoami(t).await?;
    entry()?.set_password(t).map_err(s)?;
    Ok(name)
}
#[tauri::command]
async fn current_user() -> R<String> { whoami(&token()?).await }
#[tauri::command]
fn logout() -> R<()> { entry()?.delete_credential().map_err(s) }

async fn post(url: &str, form: &[(&str, &str)]) -> R<Value> {
    http()?.post(url).header("Accept", "application/json").form(form)
        .send().await.map_err(s)?.json().await.map_err(s)
}

#[tauri::command]
async fn web_start(client_id: String) -> R<Value> {
    let v = post("https://github.com/login/device/code",
        &[("client_id", &client_id), ("scope", "repo workflow")]).await?;
    if v["device_code"].is_null() { return Err(format!("Kiểm tra Client ID và bật Device Flow: {v}")); }
    let _ = open::that("https://github.com/login/device");
    Ok(v)
}

#[tauri::command]
async fn web_wait(client_id: String, device_code: String, interval: u64) -> R<String> {
    let mut wait = interval.max(5);
    for _ in 0..(900 / wait) {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        let v = post("https://github.com/login/oauth/access_token", &[
            ("client_id", &client_id), ("device_code", &device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code")]).await?;
        if let Some(t) = v["access_token"].as_str() { return login(t.into()).await; }
        match v["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => wait += 5,
            e => return Err(format!("Đăng nhập thất bại: {e:?}")),
        }
    }
    Err("Mã đã hết hạn, hãy thử lại".into())
}

#[tauri::command]
async fn repos() -> R<Vec<String>> {
    let v: Value = http()?.get("https://api.github.com/user/repos?per_page=100&sort=pushed")
        .bearer_auth(token()?).send().await.map_err(s)?
        .error_for_status().map_err(s)?.json().await.map_err(s)?;
    Ok(v.as_array().into_iter().flatten().filter_map(|r| r["full_name"].as_str().map(String::from)).collect())
}

fn do_clone(app: AppHandle, repo: String) -> R<String> {
    let t = token()?;
    let ok = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    let name = match repo.split_once('/') {
        Some((o, n)) if ok(o) && ok(n) => n,
        _ => return Err("Repo phải có dạng chủ-sở-hữu/tên".into()),
    };
    let dir = app.path().download_dir().map_err(s)?;
    let mut dest = dir.join(name);
    let mut i = 2;
    while dest.exists() { dest = dir.join(format!("{name}-{i}")); i += 1; }
    let mut c = callbacks(&t);
    let mut last = 101;
    c.transfer_progress(|p| {
        let pct = p.received_objects() * 100 / p.total_objects().max(1);
        if pct != last { last = pct; let _ = app.emit("log", format!("Đã tải {pct}%")); }
        true
    });
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(c);
    if let Err(e) = build::RepoBuilder::new().fetch_options(fo).clone(&format!("https://github.com/{repo}.git"), &dest) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(s(e));
    }
    let _ = open::that(&dest);
    Ok(format!("Đã tải về: {}", dest.display()))
}

#[tauri::command]
async fn clone_repo(app: AppHandle, repo: String) -> R<String> {
    tauri::async_runtime::spawn_blocking(move || do_clone(app, repo)).await.map_err(s)?
}

#[tauri::command]
async fn pick_folder() -> Option<String> {
    rfd::AsyncFileDialog::new().pick_folder().await.map(|f| f.path().display().to_string())
}

fn callbacks<'a>(t: &'a str) -> RemoteCallbacks<'a> {
    let mut c = RemoteCallbacks::new();
    let mut tries = 0;
    c.credentials(move |_, _, _| {
        tries += 1;
        if tries > 2 { return Err(Error::from_str("GitHub từ chối token (kiểm tra quyền)")); }
        Cred::userpass_plaintext("x-access-token", t)
    });
    c
}

fn do_push(app: AppHandle, folder: String, repo: String, branch: String, message: String, mirror: bool) -> R<String> {
    let t = token()?;
    let log = |m: &str| { let _ = app.emit("log", m); };
    if !Path::new(&folder).is_dir() { return Err("Thư mục không tồn tại".into()); }
    if repo.split('/').count() != 2 { return Err("Repo phải có dạng chủ-sở-hữu/tên".into()); }
    // Git dir tạm: không đụng tới .git sẵn có của bạn
    let tmp = tempfile::tempdir().map_err(s)?;
    let git = Repository::init_bare(tmp.path()).map_err(s)?;
    git.set_workdir(Path::new(&folder), false).map_err(s)?;
    let mut remote = git.remote("origin", &format!("https://github.com/{repo}.git")).map_err(s)?;

    log("Đang tải lịch sử repo…");
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(callbacks(&t));
    remote.fetch(&["+refs/heads/*:refs/remotes/origin/*"], Some(&mut fo), None).map_err(s)?;
    let parent = git.find_reference(&format!("refs/remotes/origin/{branch}"))
        .ok().and_then(|r| r.peel_to_commit().ok());

    log("Đang đóng gói file…");
    let mut index = git.index().map_err(s)?;
    if let (Some(p), false) = (&parent, mirror) { index.read_tree(&p.tree().map_err(s)?).map_err(s)?; }
    let mut skipped = vec![];
    let mut big = |p: &Path, _: &[u8]| -> i32 {
        let size = std::fs::metadata(Path::new(&folder).join(p)).map(|m| m.len()).unwrap_or(0);
        if size > LIMIT { skipped.push(p.display().to_string()); 1 } else { 0 }
    };
    index.add_all(["*"], IndexAddOption::DEFAULT, Some(&mut big)).map_err(s)?;
    let tree = git.find_tree(index.write_tree().map_err(s)?).map_err(s)?;
    for f in &skipped { log(&format!("Bỏ qua (trên 100 MB): {f}")); }
    if parent.as_ref().is_some_and(|p| p.tree_id() == tree.id()) { return Ok("Không có gì thay đổi".into()); }

    let sig = Signature::now("Git Day", "git-day@users.noreply.github.com").map_err(s)?;
    let parents: Vec<&Commit> = parent.iter().collect();
    let name = format!("refs/heads/{branch}");
    git.commit(Some(&name), &sig, &sig, &message, &tree, &parents).map_err(s)?;

    log("Đang đẩy lên GitHub…");
    let rejected = RefCell::new(None);
    let mut c = callbacks(&t);
    c.push_update_reference(|_, st| { *rejected.borrow_mut() = st.map(String::from); Ok(()) });
    let mut last = 101;
    c.push_transfer_progress(|cur, total, _| {
        let pct = if total > 0 { cur * 100 / total } else { 0 };
        if pct != last { last = pct; log(&format!("Đã gửi {pct}%")); }
    });
    let mut po = PushOptions::new();
    po.remote_callbacks(c).packbuilder_parallelism(0);
    remote.push(&[format!("{name}:{name}")], Some(&mut po)).map_err(s)?;
    drop(po);
    match rejected.into_inner() {
        Some(e) => Err(format!("GitHub từ chối: {e}")),
        None => Ok("Đã đẩy xong".into()),
    }
}

#[tauri::command]
async fn push(app: AppHandle, folder: String, repo: String, branch: String, message: String, mirror: bool) -> R<String> {
    tauri::async_runtime::spawn_blocking(move || do_push(app, folder, repo, branch, message, mirror))
        .await.map_err(s)?
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![login, current_user, logout, web_start, web_wait, pick_folder, push, repos, clone_repo])
        .run(tauri::generate_context!())
        .expect("không khởi động được app");
}
