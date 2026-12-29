//! Graphical browser shell (GTK3 + WebKitGTK engine).
//! Our code owns the shell: tabs, address/search bar, bookmarks,
//! history, downloads, find-in-page, zoom, private tabs, session
//! restore, reader mode / site isolation, and navigation policy.
//! Page rendering, JS, TLS and media come from WebKitGTK (the giants'
//! shoulders) — declared openly, never disguised as our own engine.
use gtk::prelude::*;
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use javascriptcore::ValueExt as _;
use webkit2gtk::{
    CookieManagerExt as _, DownloadExt as _, FindControllerExt as _,
    HitTestResultExt as _, NavigationPolicyDecisionExt as _, PermissionRequestExt as _,
    PolicyDecisionExt as _, PrintOperationExt as _, ResponsePolicyDecisionExt as _,
    SettingsExt as _, URIRequestExt as _, WebContextExt as _, WebInspectorExt as _,
    WebViewExt as _, WebsiteDataManagerExt as _, *,
};

pub struct Config {
    pub name: &'static str,
    pub id: &'static str,
    pub tracking_protection: bool,
    pub site_isolation: bool,
    pub version: &'static str,
}

/// Turn address-bar text into a loadable URI, like the originals:
/// bare domains get https, anything else becomes a web search.
pub fn resolve_input(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return "about:home".into();
    }
    if s.starts_with("about:") || s.starts_with("view-source:") {
        return s.to_string();
    }
    if let Some(rest) = s.strip_prefix("file://") {
        return format!("file://{rest}");
    }
    if s.starts_with('/') || s.starts_with("~/") {
        let path = if let Some(r) = s.strip_prefix("~/") {
            format!("{}/{r}", std::env::var("HOME").unwrap_or_default())
        } else {
            s.to_string()
        };
        return format!("file://{}", percent_encode_path(&path));
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        // Our strict policy still guards credentials/bidi; private hosts
        // are allowed here because GUI navigation is user-initiated,
        // exactly like Firefox/Chromium (localhost development works).
        return s.to_string();
    }
    let looks_like_host = !s.contains(char::is_whitespace)
        && (s.contains('.') || s.starts_with("localhost"))
        && s.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:/%?#=&~+".contains(c));
    if looks_like_host {
        let scheme = if s.starts_with("localhost") || s.starts_with("127.") {
            "http"
        } else {
            "https"
        };
        return format!("{scheme}://{s}");
    }
    format!("https://duckduckgo.com/?q={}", percent_encode_query(s))
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn data_dir(id: &str) -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
                .join(".local/share")
        });
    let dir = base.join(id);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn clean_field(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn append_record(dir: &PathBuf, file: &str, title: &str, url: &str) {
    use std::io::Write;
    if url.starts_with("about:") {
        return;
    }
    let path = dir.join(file);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}\t{}", clean_field(title), clean_field(url));
    }
}

fn read_records(dir: &PathBuf, file: &str) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(dir.join(file)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let (t, u) = l.split_once('\t')?;
            Some((t.to_string(), u.to_string()))
        })
        .collect()
}

fn toggle_bookmark(dir: &PathBuf, title: &str, url: &str) -> bool {
    let mut recs = read_records(dir, "bookmarks.tsv");
    let existed = recs.iter().any(|(_, u)| u == url);
    if existed {
        recs.retain(|(_, u)| u != url);
    } else {
        recs.push((title.to_string(), url.to_string()));
    }
    let body: String = recs
        .iter()
        .map(|(t, u)| format!("{}\t{}\n", clean_field(t), clean_field(u)))
        .collect();
    let _ = fs::write(dir.join("bookmarks.tsv"), body);
    !existed
}

fn is_bookmarked(dir: &PathBuf, url: &str) -> bool {
    read_records(dir, "bookmarks.tsv").iter().any(|(_, u)| u == url)
}

struct State {
    cfg: Config,
    dir: PathBuf,
    window: gtk::Window,
    notebook: gtk::Notebook,
    address: gtk::Entry,
    status: gtk::Label,
    progress: gtk::ProgressBar,
    back: gtk::Button,
    forward: gtk::Button,
    star: gtk::Button,
    find_bar: gtk::Box,
    find_entry: gtk::Entry,
    context: WebContext,
    private_context: WebContext,
}

impl State {
    fn current_view(&self) -> Option<WebView> {
        let page = self.notebook.current_page()?;
        self.notebook
            .nth_page(Some(page))?
            .downcast::<WebView>()
            .ok()
    }

    fn set_status(&self, msg: &str) {
        self.status.set_text(msg);
    }

    fn refresh_chrome(&self) {
        if let Some(view) = self.current_view() {
            self.back.set_sensitive(view.can_go_back());
            self.forward.set_sensitive(view.can_go_forward());
            if !self.address.has_focus() {
                if let Some(uri) = view.uri() {
                    self.address.set_text(&uri);
                }
            }
            let title = view
                .title()
                .map(|t| t.to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| self.cfg.name.to_string());
            self.window
                .set_title(&format!("{title} — {}", self.cfg.name));
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            self.star.set_label(if is_bookmarked(&self.dir, &uri) {
                "★"
            } else {
                "☆"
            });
            let p = view.estimated_load_progress();
            if view.is_loading() && p < 1.0 {
                self.progress.set_fraction(p);
                self.progress.show();
            } else {
                self.progress.hide();
            }
        }
    }

    fn save_session(&self) {
        let mut urls = Vec::new();
        for i in 0..self.notebook.n_pages() {
            if let Some(view) = self
                .notebook
                .nth_page(Some(i))
                .and_then(|w| w.downcast::<WebView>().ok())
            {
                if let Some(uri) = view.uri() {
                    let u = uri.to_string();
                    if u.starts_with("http") {
                        urls.push(u);
                    }
                }
            }
        }
        let _ = fs::write(self.dir.join("session.txt"), urls.join("\n"));
    }

    fn internal_page(&self, kind: &str) -> String {
        let head = "<!doctype html><html lang=\"ar\" dir=\"auto\"><meta charset=\"utf-8\">\
            <style>body{font-family:sans-serif;max-width:760px;margin:40px auto;padding:0 20px;\
            background:#0f1f1a;color:#e8f2ec}a{color:#7fd6a8}li{margin:8px 0}\
            input{width:70%;padding:12px;border-radius:999px;border:1px solid #2c5}\
            button{padding:12px 22px;border-radius:999px;background:#147a4d;color:#fff;border:0}\
            .card{background:#17352a;border-radius:16px;padding:20px}</style>";
        match kind {
            "history" | "bookmarks" => {
                let file = if kind == "history" {
                    "history.tsv"
                } else {
                    "bookmarks.tsv"
                };
                let mut recs = read_records(&self.dir, file);
                recs.reverse();
                recs.dedup_by(|a, b| a.1 == b.1);
                let items: String = recs
                    .iter()
                    .take(500)
                    .map(|(t, u)| {
                        format!(
                            "<li><a href=\"{}\">{}</a><br><small>{}</small></li>",
                            html_escape(u),
                            html_escape(if t.is_empty() { u } else { t }),
                            html_escape(u)
                        )
                    })
                    .collect();
                format!(
                    "{head}<h1>{}</h1><ul>{items}</ul></html>",
                    if kind == "history" {
                        "التاريخ · History"
                    } else {
                        "الإشارات · Bookmarks"
                    }
                )
            }
            _ => format!(
                "{head}<div class=\"card\"><h1>{}</h1>\
                 <p>متصفح قابل للاستخدام المباشر: تبويبات، بحث، إشارات، تاريخ، تنزيلات، خصوصية.</p>\
                 <form action=\"https://duckduckgo.com/\" method=\"get\">\
                 <input name=\"q\" placeholder=\"ابحث أو اكتب عنوانًا…\" autofocus>\
                 <button>بحث</button></form>\
                 <p><a href=\"about:bookmarks\">الإشارات</a> · \
                 <a href=\"about:history\">التاريخ</a></p>\
                 <p><small>المحرك: WebKitGTK · الواجهة والسياسة: كودنا · {}</small></p></div></html>",
                html_escape(self.cfg.name),
                html_escape(self.cfg.version)
            ),
        }
    }

    fn load_in(&self, view: &WebView, raw: &str) {
        let uri = resolve_input(raw);
        if let Some(kind) = uri.strip_prefix("about:") {
            let html = self.internal_page(kind);
            view.load_alternate_html(&html, &uri, None);
        } else if let Some(target) = uri.strip_prefix("view-source:") {
            view.load_uri(target);
            self.set_status("مصدر الصفحة من القائمة ☰ بعد التحميل");
        } else {
            view.load_uri(&uri);
        }
    }
}

fn make_context(dir: &PathBuf, private: bool, isolation: bool) -> WebContext {
    let manager = if private {
        WebsiteDataManager::new_ephemeral()
    } else {
        WebsiteDataManager::builder()
            .base_data_directory(dir.join("data").to_string_lossy().into_owned())
            .base_cache_directory(dir.join("cache").to_string_lossy().into_owned())
            .build()
    };
    let ctx = WebContext::with_website_data_manager(&manager);
    ctx.set_process_model(ProcessModel::MultipleSecondaryProcesses);
    let _ = isolation; // MultipleSecondaryProcesses above = process-per-view isolation.
    ctx.set_tls_errors_policy(TLSErrorsPolicy::Fail);
    ctx.set_spell_checking_enabled(true);
    ctx.set_spell_checking_languages(&["ar", "en_US", "fr"]);
    if let Some(cookies) = ctx.cookie_manager() {
        cookies.set_accept_policy(CookieAcceptPolicy::NoThirdParty);
        if !private {
            cookies.set_persistent_storage(
                &dir.join("cookies.sqlite").to_string_lossy(),
                CookiePersistentStorage::Sqlite,
            );
        }
    }
    ctx
}

fn configure_settings(view: &WebView, cfg: &Config) {
    if let Some(s) = WebViewExt::settings(view) {
        s.set_enable_javascript(true);
        s.set_enable_developer_extras(true);
        s.set_enable_fullscreen(true);
        s.set_enable_webrtc(true);
        s.set_enable_media_stream(true);
        s.set_enable_encrypted_media(true);
        s.set_enable_mediasource(true);
        s.set_enable_webgl(true);
        s.set_enable_smooth_scrolling(true);
        s.set_javascript_can_open_windows_automatically(false);
        s.set_allow_top_navigation_to_data_urls(false);
        s.set_allow_universal_access_from_file_urls(false);
        s.set_media_playback_requires_user_gesture(false);
        s.set_user_agent_with_application_details(Some(cfg.id), Some(cfg.version));
    }
}

fn add_tab(state: &Rc<RefCell<State>>, uri: Option<&str>, private: bool) -> WebView {
    let (view, notebook) = {
        let st = state.borrow();
        let ctx = if private {
            &st.private_context
        } else {
            &st.context
        };
        let view = WebView::with_context(ctx);
        configure_settings(&view, &st.cfg);
        (view, st.notebook.clone())
    };
    view.set_vexpand(true);
    view.set_hexpand(true);

    // Tab label with close button.
    let label_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let label = gtk::Label::new(Some(if private { "🕶 خاص" } else { "جديد" }));
    label.set_max_width_chars(24);
    label.set_width_request(150);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let close = gtk::Button::with_label("×");
    close.set_relief(gtk::ReliefStyle::None);
    label_box.pack_start(&label, true, true, 0);
    label_box.pack_start(&close, false, false, 0);
    label_box.show_all();
    let idx = notebook.append_page(&view, Some(&label_box));
    notebook.set_tab_reorderable(&view, true);
    notebook.show_all();
    notebook.set_current_page(Some(idx));

    {
        let state_c = state.clone();
        let view_c = view.clone();
        close.connect_clicked(move |_| {
            let st = state_c.borrow();
            if let Some(page) = st.notebook.page_num(&view_c) {
                st.notebook.remove_page(Some(page));
            }
            if st.notebook.n_pages() == 0 {
                drop(st);
                add_tab(&state_c, None, false);
            } else {
                st.save_session();
                st.refresh_chrome();
            }
        });
    }

    // Title -> tab label + chrome.
    {
        let label_c = label.clone();
        let state_c = state.clone();
        view.connect_title_notify(move |v| {
            if let Some(t) = v.title() {
                if !t.is_empty() {
                    label_c.set_text(&t);
                }
            }
            state_c.borrow().refresh_chrome();
        });
    }
    {
        let state_c = state.clone();
        view.connect_uri_notify(move |_| state_c.borrow().refresh_chrome());
    }
    {
        let state_c = state.clone();
        view.connect_estimated_load_progress_notify(move |_| {
            state_c.borrow().refresh_chrome()
        });
    }
    {
        let state_c = state.clone();
        view.connect_load_changed(move |v, event| {
            let st = state_c.borrow();
            st.refresh_chrome();
            if event == LoadEvent::Finished {
                if !private {
                    let title = v.title().map(|t| t.to_string()).unwrap_or_default();
                    let uri = v.uri().map(|u| u.to_string()).unwrap_or_default();
                    append_record(&st.dir, "history.tsv", &title, &uri);
                }
                st.save_session();
            }
        });
    }
    // Navigation policy: our URL policy + tracking strip (Firefox) /
    // site isolation is by process model (Chromium). External schemes
    // go to the OS handler, never silently inside the page.
    {
        let state_c = state.clone();
        view.connect_decide_policy(move |v, decision, kind| {
            let st = state_c.borrow();
            match kind {
                PolicyDecisionType::NavigationAction => {
                    let Some(nav) = decision
                        .clone()
                        .downcast::<NavigationPolicyDecision>()
                        .ok()
                    else {
                        return false;
                    };
                    let uri = nav
                        .navigation_action()
                        .and_then(|a| a.request())
                        .and_then(|r| r.uri())
                        .map(|u| u.to_string())
                        .unwrap_or_default();
                    if uri.starts_with("about:") {
                        decision.ignore();
                        let kind = uri.trim_start_matches("about:");
                        let html = st.internal_page(kind);
                        v.load_alternate_html(&html, &uri, None);
                        return true;
                    }
                    if uri.starts_with("http://") || uri.starts_with("https://") {
                        if st.cfg.tracking_protection {
                            if let Ok(parsed) = crate::parse_url(&uri) {
                                let (clean, removed) = parsed.strip_tracking();
                                if !removed.is_empty() {
                                    decision.ignore();
                                    st.set_status(&format!(
                                        "حُذفت معاملات تتبع: {}",
                                        removed.join(", ")
                                    ));
                                    v.load_uri(&clean.serialize());
                                    return true;
                                }
                            }
                        }
                        decision.use_();
                        return true;
                    }
                    if uri.starts_with("file://") {
                        decision.use_();
                        return true;
                    }
                    decision.ignore();
                    if uri.starts_with("mailto:") || uri.starts_with("tel:") {
                        let _ = gtk::show_uri_on_window(
                            Some(&st.window),
                            &uri,
                            0,
                        );
                    } else if !uri.is_empty() {
                        st.set_status(&format!("حُظر مخطط غير آمن: {uri}"));
                    }
                    true
                }
                PolicyDecisionType::NewWindowAction => {
                    decision.ignore();
                    true
                }
                PolicyDecisionType::Response => {
                    if let Ok(resp) = decision.clone().downcast::<ResponsePolicyDecision>() {
                        if resp.is_mime_type_supported() {
                            decision.use_();
                        } else {
                            decision.download();
                        }
                        return true;
                    }
                    false
                }
                _ => false,
            }
        });
    }
    // target=_blank / window.open -> real new tab.
    {
        let state_c = state.clone();
        view.connect_create(move |_, action| {
            let uri = action
                .request()
                .and_then(|r| r.uri())
                .map(|u| u.to_string());
            let new_view = add_tab(&state_c, uri.as_deref(), private);
            Some(new_view.upcast::<gtk::Widget>())
        });
    }
    // Permissions denied by default (camera/mic/location/notifications).
    {
        let state_c = state.clone();
        view.connect_permission_request(move |_, req| {
            req.deny();
            state_c
                .borrow()
                .set_status("رُفض طلب إذن (كاميرا/ميكروفون/موقع) افتراضيًا");
            true
        });
    }
    {
        let state_c = state.clone();
        view.connect_mouse_target_changed(move |_, hit, _| {
            let st = state_c.borrow();
            if let Some(uri) = hit.link_uri() {
                st.set_status(&uri);
            } else {
                st.set_status("");
            }
        });
    }
    {
        let state_c = state.clone();
        view.connect_load_failed(move |v, _, uri, err| {
            let st = state_c.borrow();
            let html = format!(
                "<!doctype html><meta charset=utf-8><body style=\"font-family:sans-serif;\
                 max-width:640px;margin:60px auto\"><h1>تعذر التحميل</h1>\
                 <p>{}</p><p><a href=\"{}\">إعادة المحاولة</a></p></body>",
                html_escape(&err.to_string()),
                html_escape(uri)
            );
            v.load_alternate_html(&html, uri, None);
            st.set_status("فشل التحميل");
            true
        });
    }
    {
        let state_c = state.clone();
        view.connect_load_failed_with_tls_errors(move |v, uri, _, _| {
            let st = state_c.borrow();
            let html = format!(
                "<!doctype html><meta charset=utf-8><body style=\"font-family:sans-serif;\
                 max-width:640px;margin:60px auto\"><h1>⚠ خطأ شهادة TLS</h1>\
                 <p>الاتصال بـ {} غير موثوق، فأُوقف. لا تجاوز صامت.</p></body>",
                html_escape(uri)
            );
            v.load_alternate_html(&html, uri, None);
            st.set_status("خطأ شهادة TLS — أُوقف التحميل");
            true
        });
    }
    {
        let state_c = state.clone();
        view.connect_web_process_terminated(move |v, _| {
            state_c
                .borrow()
                .set_status("انهارت عملية الصفحة — إعادة تحميل…");
            v.reload();
        });
    }

    {
        let st = state.borrow();
        st.load_in(&view, uri.unwrap_or("about:home"));
        st.refresh_chrome();
    }
    view
}

fn toolbar_button(label: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    b.set_tooltip_text(Some(tip));
    b.set_relief(gtk::ReliefStyle::None);
    b
}

pub fn run(cfg: Config, initial: Option<String>) -> ExitCode {
    if gtk::init().is_err() {
        eprintln!("لا يمكن فتح واجهة رسومية (لا DISPLAY؟) — جرّب أمر browse النصي");
        return ExitCode::FAILURE;
    }
    let dir = data_dir(cfg.id);
    let context = make_context(&dir, false, cfg.site_isolation);
    let private_context = make_context(&dir, true, cfg.site_isolation);

    // Downloads -> ~/Downloads, unique names, status updates.
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(cfg.name);
    window.set_default_size(1280, 820);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    let back = toolbar_button("←", "رجوع Alt+Left");
    let forward = toolbar_button("→", "تقدم Alt+Right");
    let reload = toolbar_button("⟳", "إعادة تحميل Ctrl+R");
    let home = toolbar_button("⌂", "الرئيسية");
    let address = gtk::Entry::new();
    address.set_placeholder_text(Some("ابحث أو اكتب عنوانًا…"));
    let star = toolbar_button("☆", "إشارة Ctrl+D");
    let new_tab = toolbar_button("＋", "تبويب جديد Ctrl+T");
    let private_btn = toolbar_button("🕶", "تبويب خاص");
    let reader = toolbar_button("📖", "وضع القراءة");
    let menu = gtk::MenuButton::new();
    menu.set_label("☰");
    bar.pack_start(&back, false, false, 2);
    bar.pack_start(&forward, false, false, 2);
    bar.pack_start(&reload, false, false, 2);
    bar.pack_start(&home, false, false, 2);
    bar.pack_start(&address, true, true, 4);
    bar.pack_start(&star, false, false, 2);
    bar.pack_start(&new_tab, false, false, 2);
    bar.pack_start(&private_btn, false, false, 2);
    bar.pack_start(&reader, false, false, 2);
    bar.pack_start(&menu, false, false, 2);

    let progress = gtk::ProgressBar::new();
    progress.set_no_show_all(true);
    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    let find_entry = gtk::Entry::new();
    find_entry.set_placeholder_text(Some("بحث في الصفحة…"));
    let find_prev = toolbar_button("↑", "السابق");
    let find_next = toolbar_button("↓", "التالي");
    let find_close = toolbar_button("×", "إغلاق");
    find_bar.pack_start(&find_entry, true, true, 4);
    find_bar.pack_start(&find_prev, false, false, 2);
    find_bar.pack_start(&find_next, false, false, 2);
    find_bar.pack_start(&find_close, false, false, 2);
    find_bar.set_no_show_all(true);
    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);

    root.pack_start(&bar, false, false, 4);
    root.pack_start(&progress, false, false, 0);
    root.pack_start(&notebook, true, true, 0);
    root.pack_start(&find_bar, false, false, 2);
    root.pack_start(&status, false, false, 4);
    window.add(&root);

    let state = Rc::new(RefCell::new(State {
        cfg,
        dir: dir.clone(),
        window: window.clone(),
        notebook: notebook.clone(),
        address: address.clone(),
        status: status.clone(),
        progress: progress.clone(),
        back: back.clone(),
        forward: forward.clone(),
        star: star.clone(),
        find_bar: find_bar.clone(),
        find_entry: find_entry.clone(),
        context: context.clone(),
        private_context: private_context.clone(),
    }));

    // Download handling on both contexts.
    for ctx in [&context, &private_context] {
        let state_c = state.clone();
        ctx.connect_download_started(move |_, download| {
            let state_d = state_c.clone();
            download.connect_decide_destination(move |dl, suggested| {
                let downloads = PathBuf::from(
                    std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()),
                )
                .join("Downloads");
                let _ = fs::create_dir_all(&downloads);
                let name = PathBuf::from(suggested)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "download".into());
                let mut dest = downloads.join(&name);
                let mut i = 1;
                while dest.exists() {
                    dest = downloads.join(format!("{name}.{i}"));
                    i += 1;
                }
                dl.set_destination(&format!("file://{}", dest.to_string_lossy()));
                state_d
                    .borrow()
                    .set_status(&format!("تنزيل: {}", dest.display()));
                true
            });
            let state_f = state_c.clone();
            download.connect_finished(move |dl| {
                let dest = dl.destination().map(|d| d.to_string()).unwrap_or_default();
                state_f
                    .borrow()
                    .set_status(&format!("اكتمل التنزيل: {dest}"));
            });
            let state_e = state_c.clone();
            download.connect_failed(move |_, err| {
                state_e
                    .borrow()
                    .set_status(&format!("فشل التنزيل: {err}"));
            });
        });
    }

    // Menu.
    let menu_items: Vec<(&str, Box<dyn Fn(&Rc<RefCell<State>>)>)> = vec![
        ("تبويب جديد", Box::new(|s| { add_tab(s, None, false); })),
        ("تبويب خاص", Box::new(|s| { add_tab(s, None, true); })),
        ("الإشارات", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() { s.borrow().load_in(&v, "about:bookmarks"); }
        })),
        ("التاريخ", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() { s.borrow().load_in(&v, "about:history"); }
        })),
        ("بحث في الصفحة Ctrl+F", Box::new(|s| {
            let st = s.borrow();
            st.find_bar.show();
            st.find_entry.grab_focus();
        })),
        ("تكبير +", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() { v.set_zoom_level((v.zoom_level() + 0.1).min(5.0)); }
        })),
        ("تصغير −", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() { v.set_zoom_level((v.zoom_level() - 0.1).max(0.25)); }
        })),
        ("حجم طبيعي", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() { v.set_zoom_level(1.0); }
        })),
        ("طباعة Ctrl+P", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() {
                let op = PrintOperation::new(&v);
                op.run_dialog(Some(&s.borrow().window));
            }
        })),
        ("حفظ الصفحة", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() {
                let downloads = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join("Downloads");
                let _ = fs::create_dir_all(&downloads);
                let file = gtk::gio::File::for_path(downloads.join("page.mhtml"));
                let s2 = s.clone();
                v.save_to_file(&file, SaveMode::Mhtml, None::<&gtk::gio::Cancellable>, move |r| {
                    s2.borrow().set_status(match r {
                        Ok(()) => "حُفظت الصفحة في Downloads/page.mhtml",
                        Err(_) => "فشل حفظ الصفحة",
                    });
                });
            }
        })),
        ("مصدر الصفحة", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() {
                let v2 = v.clone();
                v.evaluate_javascript(
                    "document.documentElement.outerHTML", None, None,
                    None::<&gtk::gio::Cancellable>,
                    move |result| {
                        if let Ok(value) = result {
                            let src = value.to_str().to_string();
                            let page = format!(
                                "<!doctype html><meta charset=utf-8><pre style=\"white-space:pre-wrap\">{}</pre>",
                                html_escape(&src)
                            );
                            v2.load_html(&page, None);
                        }
                    },
                );
            }
        })),
        ("أدوات المطور F12", Box::new(|s| {
            if let Some(v) = s.borrow().current_view() {
                if let Some(inspector) = v.inspector() {
                    inspector.show();
                }
            }
        })),
        ("مسح الكوكيز والذاكرة", Box::new(|s| {
            let st = s.borrow();
            if let Some(cm) = st.context.cookie_manager() {
                cm.delete_all_cookies();
            }
            st.context.clear_cache();
            st.set_status("مُسحت الكوكيز والذاكرة المؤقتة");
        })),
    ];
    let gtk_menu = gtk::Menu::new();
    for (label, action) in menu_items {
        let item = gtk::MenuItem::with_label(label);
        let state_c = state.clone();
        item.connect_activate(move |_| action(&state_c));
        gtk_menu.append(&item);
    }
    gtk_menu.show_all();
    menu.set_popup(Some(&gtk_menu));

    // Toolbar actions.
    {
        let s = state.clone();
        back.connect_clicked(move |_| {
            if let Some(v) = s.borrow().current_view() { v.go_back(); }
        });
    }
    {
        let s = state.clone();
        forward.connect_clicked(move |_| {
            if let Some(v) = s.borrow().current_view() { v.go_forward(); }
        });
    }
    {
        let s = state.clone();
        reload.connect_clicked(move |_| {
            if let Some(v) = s.borrow().current_view() {
                if v.is_loading() { v.stop_loading(); } else { v.reload(); }
            }
        });
    }
    {
        let s = state.clone();
        home.connect_clicked(move |_| {
            let st = s.borrow();
            if let Some(v) = st.current_view() { st.load_in(&v, "about:home"); }
        });
    }
    {
        let s = state.clone();
        address.connect_activate(move |entry| {
            let text = entry.text().to_string();
            let st = s.borrow();
            if let Some(v) = st.current_view() {
                st.load_in(&v, &text);
                v.grab_focus();
            }
        });
    }
    {
        let s = state.clone();
        star.connect_clicked(move |_| {
            let st = s.borrow();
            if let Some(v) = st.current_view() {
                let uri = v.uri().map(|u| u.to_string()).unwrap_or_default();
                let title = v.title().map(|t| t.to_string()).unwrap_or_default();
                let added = toggle_bookmark(&st.dir, &title, &uri);
                st.set_status(if added { "أُضيفت إشارة ★" } else { "حُذفت الإشارة" });
                st.refresh_chrome();
            }
        });
    }
    {
        let s = state.clone();
        new_tab.connect_clicked(move |_| { add_tab(&s, None, false); });
    }
    {
        let s = state.clone();
        private_btn.connect_clicked(move |_| { add_tab(&s, None, true); });
    }
    {
        let s = state.clone();
        reader.connect_clicked(move |_| {
            let view = s.borrow().current_view();
            if let Some(v) = view {
                let s2 = s.clone();
                let v2 = v.clone();
                v.evaluate_javascript(
                    "document.documentElement.outerHTML",
                    None,
                    None,
                    None::<&gtk::gio::Cancellable>,
                    move |result| {
                        if let Ok(value) = result {
                            let html = value.to_str().to_string();
                            let text = crate::render_text(&html);
                            let paras: String = text
                                .lines()
                                .map(|l| format!("<p>{}</p>", html_escape(l)))
                                .collect();
                            let page = format!(
                                "<!doctype html><meta charset=utf-8><body style=\"font-family:serif;\
                                 max-width:680px;margin:40px auto;font-size:19px;line-height:1.8\">{paras}</body>"
                            );
                            v2.load_html(&page, None);
                            s2.borrow().set_status("وضع القراءة");
                        }
                    },
                );
            }
        });
    }
    {
        let s = state.clone();
        notebook.connect_switch_page(move |_, _, _| {
            s.borrow().refresh_chrome();
        });
    }
    // Find bar.
    {
        let s = state.clone();
        find_entry.connect_changed(move |entry| {
            let st = s.borrow();
            if let Some(v) = st.current_view() {
                if let Some(fc) = v.find_controller() {
                    let text = entry.text().to_string();
                    if text.is_empty() {
                        fc.search_finish();
                    } else {
                        fc.search(
                            &text,
                            (FindOptions::CASE_INSENSITIVE | FindOptions::WRAP_AROUND).bits(),
                            1000,
                        );
                    }
                }
            }
        });
    }
    {
        let s = state.clone();
        find_next.connect_clicked(move |_| {
            if let Some(v) = s.borrow().current_view() {
                if let Some(fc) = v.find_controller() { fc.search_next(); }
            }
        });
    }
    {
        let s = state.clone();
        find_prev.connect_clicked(move |_| {
            if let Some(v) = s.borrow().current_view() {
                if let Some(fc) = v.find_controller() { fc.search_previous(); }
            }
        });
    }
    {
        let s = state.clone();
        find_close.connect_clicked(move |_| {
            let st = s.borrow();
            st.find_bar.hide();
            if let Some(v) = st.current_view() {
                if let Some(fc) = v.find_controller() { fc.search_finish(); }
                v.grab_focus();
            }
        });
    }

    // Keyboard shortcuts, like the originals.
    {
        let s = state.clone();
        window.connect_key_press_event(move |_, key| {
            use gtk::gdk::keys::constants as k;
            let ctrl = key.state().contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let alt = key.state().contains(gtk::gdk::ModifierType::MOD1_MASK);
            let val = key.keyval();
            let st = s.borrow();
            let view = st.current_view();
            let handled = if ctrl && (val == k::t || val == k::T) {
                drop(st);
                add_tab(&s, None, false);
                true
            } else if ctrl && (val == k::w || val == k::W) {
                if let Some(v) = view {
                    if let Some(page) = st.notebook.page_num(&v) {
                        st.notebook.remove_page(Some(page));
                    }
                    if st.notebook.n_pages() == 0 {
                        drop(st);
                        add_tab(&s, None, false);
                    }
                }
                true
            } else if ctrl && (val == k::l || val == k::L) {
                st.address.grab_focus();
                st.address.select_region(0, -1);
                true
            } else if ctrl && (val == k::r || val == k::R) {
                if let Some(v) = view { v.reload(); }
                true
            } else if ctrl && (val == k::f || val == k::F) {
                st.find_bar.show();
                st.find_entry.grab_focus();
                true
            } else if ctrl && (val == k::d || val == k::D) {
                if let Some(v) = view {
                    let uri = v.uri().map(|u| u.to_string()).unwrap_or_default();
                    let title = v.title().map(|t| t.to_string()).unwrap_or_default();
                    toggle_bookmark(&st.dir, &title, &uri);
                    st.refresh_chrome();
                }
                true
            } else if ctrl && (val == k::p || val == k::P) {
                if let Some(v) = view {
                    PrintOperation::new(&v).run_dialog(Some(&st.window));
                }
                true
            } else if ctrl && (val == k::plus || val == k::equal) {
                if let Some(v) = view { v.set_zoom_level((v.zoom_level() + 0.1).min(5.0)); }
                true
            } else if ctrl && val == k::minus {
                if let Some(v) = view { v.set_zoom_level((v.zoom_level() - 0.1).max(0.25)); }
                true
            } else if ctrl && val == k::_0 {
                if let Some(v) = view { v.set_zoom_level(1.0); }
                true
            } else if alt && val == k::Left {
                if let Some(v) = view { v.go_back(); }
                true
            } else if alt && val == k::Right {
                if let Some(v) = view { v.go_forward(); }
                true
            } else if val == k::F12 {
                if let Some(v) = view {
                    if let Some(inspector) = v.inspector() { inspector.show(); }
                }
                true
            } else if val == k::Escape && st.find_bar.is_visible() {
                st.find_bar.hide();
                true
            } else {
                false
            };
            if handled {
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
    }

    window.connect_delete_event(|_, _| {
        gtk::main_quit();
        gtk::glib::Propagation::Proceed
    });

    // First tab(s): explicit URL, else restore session, else home.
    match initial {
        Some(url) => {
            add_tab(&state, Some(&url), false);
        }
        None => {
            let saved = fs::read_to_string(dir.join("session.txt"))
                .unwrap_or_default();
            let urls: Vec<&str> = saved.lines().filter(|l| l.starts_with("http")).collect();
            if urls.is_empty() {
                add_tab(&state, None, false);
            } else {
                for u in urls.iter().take(20) {
                    add_tab(&state, Some(u), false);
                }
                notebook.set_current_page(Some(0));
            }
        }
    }

    window.show_all();
    find_bar.hide();
    progress.hide();
    state.borrow().refresh_chrome();
    gtk::main();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod gui_tests {
    use super::*;

    #[test]
    fn address_bar_resolution() {
        assert_eq!(resolve_input("example.com"), "https://example.com");
        assert_eq!(resolve_input("localhost:8080/x"), "http://localhost:8080/x");
        assert_eq!(resolve_input("https://a.b/c"), "https://a.b/c");
        assert!(resolve_input("مرحبا بالعالم").starts_with("https://duckduckgo.com/?q="));
        assert_eq!(resolve_input(""), "about:home");
        assert_eq!(resolve_input("/tmp/a b.html"), "file:///tmp/a%20b.html");
    }

    #[test]
    fn escaping() {
        assert_eq!(html_escape("<a>&\""), "&lt;a&gt;&amp;&quot;");
    }
}
