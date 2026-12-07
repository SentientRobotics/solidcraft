//! Files a host page keeps (#8517). With `?embed=app` the whole app runs in a page that keeps the
//! designs itself: the page hands the app its files with `solidcraft.host(provider)`
//! (docs/browser-api.md), and Open, Import, Save, Save As, Export and the recent designs go to it
//! instead of the browser's storage, file dialogs and downloads. To the engine such a file is
//! `/host/<path>`, `<path>` being the page's own name for it.
//!
//! The path logic is plain Rust and tested natively; the browser calls are wasm-only.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

/// Where a file the host page keeps appears to the engine.
pub const PREFIX: &str = "/host/";

/// The longest name the page may give a file.
pub const MAX_PATH: usize = 4096;

/// The largest file the page may hand over.
pub const MAX_BYTES: usize = 1 << 30;

/// The engine path of the page's file `key`: a relative path of named parts separated by `/`.
/// None for a name the engine can't hold (empty, absolute, with `.` or `..` parts, empty parts,
/// backslashes or control characters, or too long).
pub fn path(key: &str) -> Option<String> {
    let valid = !key.is_empty()
        && key.len() <= MAX_PATH
        && !key.chars().any(|c| c.is_control() || c == '\\')
        && key.split('/').all(|part| !matches!(part, "" | "." | ".."));
    valid.then(|| format!("{PREFIX}{key}"))
}

/// The page's name for the engine path `path`, when it is one of the page's files.
pub fn key(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX).filter(|key| self::path(key).is_some())
}

/// The file name the page shows for `key`: its last part.
pub fn file_name(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// The recent designs the page lists, as engine paths: names it can't hold are left out, each
/// is listed once, and at most `max`.
pub fn recent(keys: &[String], max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in keys.iter().filter_map(|key| path(key)) {
        if out.len() < max && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

#[cfg(target_arch = "wasm32")]
pub use web::*;

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::mpsc::Receiver;

    use js_sys::{Array, ArrayBuffer, Function, Object, Promise, Reflect, Uint8Array};
    use solidcraft_engine::io::vfs;
    use solidcraft_ui_egui::{OpenFilter, Services, SolveApp};
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};
    use wasm_bindgen_futures::{JsFuture, spawn_local};

    use super::{MAX_BYTES, file_name, key, path, recent};
    use crate::files::err;

    /// The page's file services and what they brought back for the app's next frame.
    pub struct Host {
        provider: RefCell<Option<Object>>,
        /// Designs read from the page for a recent entry: open them.
        opened: RefCell<Vec<String>>,
        /// Files the page asked the app to open (`solidcraft.open`): open them as Open does.
        chosen: RefCell<Vec<String>>,
        /// Recent designs the page no longer has.
        gone: RefCell<Vec<String>>,
        /// The page's own list of recent designs, when it gave one.
        recent: RefCell<Option<Vec<String>>>,
        messages: RefCell<Vec<(String, bool)>>,
        ctx: egui::Context,
    }

    impl Host {
        pub fn new(ctx: &egui::Context) -> Rc<Self> {
            Rc::new(Self {
                provider: RefCell::default(),
                opened: RefCell::default(),
                chosen: RefCell::default(),
                gone: RefCell::default(),
                recent: RefCell::default(),
                messages: RefCell::default(),
                ctx: ctx.clone(),
            })
        }

        fn say(&self, text: String, error: bool) {
            self.messages.borrow_mut().push((text, error));
            self.ctx.request_repaint();
        }

        /// The page connects its files (or, with `null`, takes them away). Its values come from
        /// another window, where `instanceof` does not hold: they are looked at by their shape.
        fn connect(&self, provider: &JsValue) {
            let provider = provider.is_object().then(|| provider.clone().unchecked_into::<Object>());
            if let Some(keys) = provider.as_ref().and_then(|p| Reflect::get(p, &"recent".into()).ok()).filter(Array::is_array) {
                let keys: Vec<String> = Array::from(&keys).iter().filter_map(|k| k.as_string()).collect();
                *self.recent.borrow_mut() = Some(recent(&keys, solidcraft_ui_egui::home::MAX_RECENT));
            }
            *self.provider.borrow_mut() = provider;
            self.ctx.request_repaint();
        }
    }

    /// `solidcraft.host(provider)` on the page's browser API.
    pub fn expose(host: &Rc<Host>) -> Result<(), JsValue> {
        let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
        let api = Reflect::get(&window, &"solidcraft".into())?;
        let connecting = host.clone();
        let connect = Closure::<dyn Fn(JsValue)>::new(move |provider: JsValue| connecting.connect(&provider)).into_js_value();
        Reflect::set(&api, &"host".into(), &connect)?;
        let opening = host.clone();
        let open = Closure::<dyn Fn(JsValue) -> Promise>::new(move |key: JsValue| open_file(&opening, key.as_string())).into_js_value();
        Reflect::set(&api, &"open".into(), &open)?;
        Ok(())
    }

    /// The app's file services, all answered by the page.
    pub fn services(host: &Rc<Host>) -> Services {
        let (opener, saver, writer, restorer) = (host.clone(), host.clone(), host.clone(), host.clone());
        Services {
            pick_open: Some(Box::new(move |filters: &[OpenFilter]| Box::pin(pick_open(&opener, filters)))),
            pick_save: Some(Box::new(move |name: &str, exts: &[&str]| Box::pin(pick_save(&saver, name, exts)))),
            persist_design: Some(Box::new(move |path, bytes| persist_design(&writer, path, bytes))),
            can_restore: Some(Box::new(|path: &str| key(path).is_some())),
            restore_file: Some(Box::new(move |path: &str| restore(&restorer, path))),
            ..Default::default()
        }
    }

    /// Call the page's `method` with `request` and wait for its answer.
    async fn call(host: &Host, method: &str, request: &Object) -> Result<JsValue, String> {
        let provider = host.provider.borrow().clone().ok_or_else(|| solidcraft_ui_egui::tr!("web.host_not_connected").to_string())?;
        let function: Function = Reflect::get(&provider, &method.into())
            .ok()
            .filter(JsValue::is_function)
            .map(JsCast::unchecked_into)
            .ok_or_else(|| solidcraft_ui_egui::tr!("web.host_cannot", method = method).to_string())?;
        let answer = function.call1(&provider, request).map_err(err)?;
        JsFuture::from(Promise::resolve(&answer)).await.map_err(err)
    }

    fn object(entries: &[(&str, JsValue)]) -> Object {
        let object = Object::new();
        for (name, value) in entries {
            let _ = Reflect::set(&object, &(*name).into(), value);
        }
        object
    }

    fn strings(values: impl IntoIterator<Item = impl AsRef<str>>) -> Array {
        values.into_iter().map(|v| JsValue::from_str(v.as_ref())).collect()
    }

    /// A file's contents as the page gave them: a `Uint8Array`, an `ArrayBuffer`, a `Blob` or text.
    async fn bytes(value: JsValue) -> Result<Vec<u8>, String> {
        let too_big = || format!("larger than {} MiB", MAX_BYTES >> 20);
        if let Some(text) = value.as_string() {
            return if text.len() > MAX_BYTES { Err(too_big()) } else { Ok(text.into_bytes()) };
        }
        let field = |name: &str| Reflect::get(&value, &name.into()).unwrap_or(JsValue::UNDEFINED);
        let number = |name: &str| field(name).as_f64().unwrap_or(0.0);
        let array = if ArrayBuffer::is_view(&value) {
            Uint8Array::new_with_byte_offset_and_length(&field("buffer"), number("byteOffset") as u32, number("byteLength") as u32)
        } else if value.is_object() && field("byteLength").as_f64().is_some() {
            Uint8Array::new(&value)
        } else if value.is_object() && field("arrayBuffer").is_function() {
            if number("size") > MAX_BYTES as f64 {
                return Err(too_big());
            }
            let read: Function = field("arrayBuffer").unchecked_into();
            let buffer = read.call0(&value).map_err(err)?;
            Uint8Array::new(&JsFuture::from(Promise::resolve(&buffer)).await.map_err(err)?)
        } else {
            return Err("the file's data must be a Uint8Array, an ArrayBuffer, a Blob or a string".into());
        };
        if array.length() as usize > MAX_BYTES { Err(too_big()) } else { Ok(array.to_vec()) }
    }

    /// Open and Import: the page picks a file and hands it over. The answer is its engine path.
    fn pick_open(host: &Rc<Host>, filters: &[OpenFilter]) -> impl std::future::Future<Output = Option<String>> + use<> {
        let offered = OpenFilter::every(filters);
        let extensions = if offered.is_empty() { crate::disk::picker_extensions() } else { offered };
        let kinds: Array = filters
            .iter()
            .map(|f| JsValue::from(object(&[("label", f.label.as_str().into()), ("extensions", strings(&f.extensions).into())])))
            .collect();
        let request = object(&[("extensions", strings(&extensions).into()), ("kinds", kinds.into())]);
        let host = host.clone();
        async move {
            let opened = async {
                let answer = call(&host, "open", &request).await?;
                if answer.is_null() || answer.is_undefined() {
                    return Ok(None);
                }
                let key = Reflect::get(&answer, &"path".into()).ok().and_then(|k| k.as_string()).ok_or("the page named no path")?;
                let path = path(&key).ok_or_else(|| format!("{key}: not a file name SolidCraft can keep"))?;
                let data = bytes(Reflect::get(&answer, &"data".into()).map_err(err)?).await.map_err(|e| format!("{key}: {e}"))?;
                vfs::insert(&path, data);
                Ok::<_, String>(Some(path))
            };
            let result = opened.await;
            host.ctx.request_repaint();
            result.unwrap_or_else(|e| {
                host.say(e, true);
                None
            })
        }
    }

    /// Save As and Export: the page names the file. The answer is its engine path; the design or
    /// export is then written there and handed to the page ([`persist_design`], [`flush`]).
    fn pick_save(host: &Rc<Host>, name: &str, exts: &[&str]) -> impl std::future::Future<Output = Option<String>> + use<> {
        let design = exts.contains(&solidcraft_engine::io::DESIGN_EXT) || exts.contains(&solidcraft_engine::io::DRAWING_EXT);
        let request = object(&[("name", name.into()), ("extensions", strings(exts).into()), ("design", design.into())]);
        let host = host.clone();
        async move {
            let named = async {
                let answer = call(&host, "saveAs", &request).await?;
                if answer.is_null() || answer.is_undefined() {
                    return Ok(None);
                }
                let key = answer.as_string().ok_or("the page named no path")?;
                path(&key).map(Some).ok_or_else(|| format!("{key}: not a file name SolidCraft can keep"))
            };
            let result = named.await;
            host.ctx.request_repaint();
            result.unwrap_or_else(|e| {
                host.say(e, true);
                None
            })
        }
    }

    /// Hand the page a file to keep. The design flag says whether it is a design (Save, Save As)
    /// rather than an export.
    async fn write(host: &Host, key: &str, bytes: &[u8], design: bool) -> Result<(), String> {
        let request =
            object(&[("path", key.into()), ("name", file_name(key).into()), ("data", Uint8Array::from(bytes).into()), ("design", design.into())]);
        call(host, "write", &request).await.map(|_| ())
    }

    /// Save and Save As: the design counts as saved once the page has taken it.
    fn persist_design(host: &Rc<Host>, path: String, bytes: Vec<u8>) -> Receiver<Result<(), String>> {
        let (done, reply) = std::sync::mpsc::channel();
        let shown = solidcraft_ui_egui::display_user_path(&path).to_string();
        let Some(key) = key(&path).map(str::to_string) else {
            let _ = done.send(Err(format!("{shown}: {}", solidcraft_ui_egui::tr!("web.host_save_as"))));
            return reply;
        };
        flush(host);
        let snapshot = vfs::snapshot(&path);
        let host = host.clone();
        spawn_local(async move {
            let result = write(&host, &key, &bytes, true).await;
            if result.is_ok() {
                vfs::insert_if_unchanged(&path, snapshot, bytes);
            }
            let _ = done.send(result.map_err(|e| format!("{shown}: {e}")));
            host.ctx.request_repaint();
        });
        reply
    }

    /// What commands wrote to the page's files (exports): hand it over. Other paths stay in
    /// memory, as in the editing embed.
    pub fn flush(host: &Rc<Host>) {
        for (path, bytes) in vfs::take_writes() {
            let Some(key) = key(&path).map(str::to_string) else { continue };
            let host = host.clone();
            spawn_local(async move {
                if let Err(e) = write(&host, &key, &bytes, false).await {
                    host.say(format!("{key}: {e}"), true);
                }
            });
        }
    }

    /// The page's file `key`, read from the page; `None` when it has no such file.
    async fn read(host: &Host, key: &str) -> Result<Option<Vec<u8>>, String> {
        let answer = call(host, "read", &object(&[("path", key.into())])).await?;
        if answer.is_null() || answer.is_undefined() {
            return Ok(None);
        }
        bytes(answer).await.map(Some)
    }

    /// `solidcraft.open(key)`: the page's file `key` (a design, a CAD or mesh file, a KiCad board)
    /// read from the page and opened as Open opens a chosen file. The promise is `true` once the
    /// file is read and its open has begun, `false` when the page has no such file.
    fn open_file(host: &Rc<Host>, key: Option<String>) -> Promise {
        let Some((key, path)) = key.and_then(|key| path(&key).map(|path| (key, path))) else {
            return Promise::reject(&JsValue::from_str("solidcraft.open: not a name the page's files can have"));
        };
        let host = host.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            match read(&host, &key).await {
                Ok(Some(data)) => {
                    vfs::insert(&path, data);
                    host.chosen.borrow_mut().push(path);
                    host.ctx.request_repaint();
                    Ok(JsValue::TRUE)
                }
                Ok(None) => Ok(JsValue::FALSE),
                Err(e) => Err(JsValue::from_str(&format!("{key}: {e}"))),
            }
        })
    }

    /// A recent design that is not in memory: read it from the page, then open it.
    fn restore(host: &Rc<Host>, path: &str) {
        let Some(key) = key(path).map(str::to_string) else { return };
        let (host, path) = (host.clone(), path.to_string());
        spawn_local(async move {
            match read(&host, &key).await {
                Ok(Some(data)) => {
                    vfs::insert(&path, data);
                    host.opened.borrow_mut().push(path);
                    host.ctx.request_repaint();
                }
                Ok(None) => {
                    host.gone.borrow_mut().push(path);
                    host.say(format!("{key}: {}", solidcraft_ui_egui::tr!("web.host_gone")), true);
                }
                Err(e) => host.say(format!("{key}: {e}"), true),
            }
        });
    }

    /// Each frame: hand over what was written, open what the page sent, take its recent designs.
    pub fn tick(host: &Rc<Host>, app: &mut SolveApp) {
        flush(host);
        let opened: Vec<_> = host.opened.borrow_mut().drain(..).collect();
        for path in opened {
            app.open_path_async(&path);
        }
        let chosen: Vec<_> = host.chosen.borrow_mut().drain(..).collect();
        for path in chosen {
            app.open_chosen_file(&path);
        }
        for path in host.gone.borrow_mut().drain(..) {
            app.home.recent.retain(|r| *r != path);
            app.home.opened_at.remove(&path);
        }
        if let Some(recent) = host.recent.borrow_mut().take() {
            app.home.recent = recent;
        }
        let messages: Vec<_> = host.messages.borrow_mut().drain(..).collect();
        for (text, error) in messages {
            app.set_status(text, error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_file_is_a_relative_path_under_the_host_prefix() {
        assert_eq!(path("Bracket.sc").as_deref(), Some("/host/Bracket.sc"));
        assert_eq!(path("cad/parts/Bracket.sc").as_deref(), Some("/host/cad/parts/Bracket.sc"));
        assert_eq!(path("Fan mount (2).step").as_deref(), Some("/host/Fan mount (2).step"));
        for refused in ["", "/abs.sc", "a//b.sc", "a/", "./a.sc", "a/../b.sc", "..", "a\\b.sc", "a\nb.sc", "a\u{0}b.sc"] {
            assert_eq!(path(refused), None, "{refused:?}");
        }
        assert_eq!(path(&"x".repeat(MAX_PATH + 1)), None);
        assert!(path(&"x".repeat(MAX_PATH)).is_some());
    }

    #[test]
    fn only_a_host_path_names_a_host_file() {
        assert_eq!(key("/host/cad/Bracket.sc"), Some("cad/Bracket.sc"));
        for other in ["/opfs/Bracket.sc", "/disk/id/Bracket.sc", "/upload/a.step", "/host/", "/host//a.sc", "/host/../a.sc", "Bracket.sc"] {
            assert_eq!(key(other), None, "{other}");
        }
        assert_eq!(file_name("cad/parts/Bracket.sc"), "Bracket.sc");
        assert_eq!(file_name("Bracket.sc"), "Bracket.sc");
    }

    #[test]
    fn the_hosts_recent_designs_are_listed_once_up_to_the_limit() {
        let keys: Vec<String> = ["a.sc", "../b.sc", "a.sc", "c.sc", "d.sc"].iter().map(|k| k.to_string()).collect();
        assert_eq!(recent(&keys, 12), ["/host/a.sc", "/host/c.sc", "/host/d.sc"]);
        assert_eq!(recent(&keys, 2), ["/host/a.sc", "/host/c.sc"]);
    }
}
