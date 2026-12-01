//! Native macOS Accessibility (`AXUIElement`) driver for Google `Gemini.app`.
//!
//! Uses direct FFI bindings to `ApplicationServices.framework` and `CoreFoundation.framework`
//! with RAII `CfRef` guards—zero Python, zero Node, zero external helper daemons.

use crate::compat::{AxProbeReport, CompatBaseline};
#[cfg(target_os = "macos")]
use crate::compat::SelectorProbe;
use crate::protocol::{
    ConversationItem, DeltaCallback, DesktopBackend, HealthReport, StatusCallback, TurnOutcome,
    TurnRequest,
};
#[cfg(target_os = "macos")]
use crate::protocol::{GeminiMode, TurnStatus};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use chrono::Utc;
    use std::ffi::{c_char, c_void, CStr};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type AXUIElementRef = *const c_void;
    type CFIndex = isize;
    type CFStringEncoding = u32;
    type AXError = i32;

    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
    const K_AX_ERROR_SUCCESS: AXError = 0;
    const MAX_WALK_NODES: usize = 1600;
    const MAX_WALK_DEPTH: usize = 24;

    const CONFIRMATION_CARD_IDS: &[&str] = &[
        "ActionCardRemyConfirmationCard",
        "ActionCardRemyElicitationCard",
        "AgentWaitingForInputRow",
        "InlineConfirmationSlotView",
        "tab_stop_Continue",
    ];

    const CHROME_TEXTS: &[&str] = &[
        "Gemini is AI and can make mistakes.",
        "问问 Gemini",
        "分配任务",
        "描述任务",
        "Ask Gemini",
        "Assign a task",
        "Describe a task",
        "Message Gemini",
        "附加",
        "共享屏幕",
        "使用麦克风",
        "Speak to Window",
        "对话",
        "任务",
        "Chat",
        "Task",
        "Folders",
        "文件夹",
        "拷贝",
        "Copy",
        "Copy response",
        "提交",
        "Submit",
        "Send",
        "停止回答",
        "停止",
        "Stop",
        "Stop response",
        "What’s next?",
        "What's next?",
        "接下来做什么？",
        "Tag me in! What’s next?",
        "Tag me in! What's next?",
        "Gemini",
    ];

    const SIDEBAR_STATIC: &[&str] = &[
        "发起新对话",
        "New chat",
        "New Chat",
        "搜索",
        "Search",
        "对话",
        "Chats",
        "任务",
        "Tasks",
        "全部",
        "All",
        "设置",
        "Settings",
        "临时对话",
        "Temporary chat",
    ];

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFBooleanFalse: CFBooleanRef;

        fn CFRelease(cf: CFTypeRef);
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFBooleanRef) -> bool;
        fn CFArrayGetCount(arr: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(arr: CFArrayRef, idx: CFIndex) -> CFTypeRef;
        fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external: bool,
        ) -> CFStringRef;
        fn CFStringGetLength(s: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: CFStringEncoding) -> CFIndex;
        fn CFStringGetCString(
            s: CFStringRef,
            buf: *mut c_char,
            buf_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementSetMessagingTimeout(el: AXUIElementRef, timeout_in_seconds: f32) -> AXError;
        fn AXUIElementCopyAttributeValue(
            el: AXUIElementRef,
            attr: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXUIElementSetAttributeValue(
            el: AXUIElementRef,
            attr: CFStringRef,
            value: CFTypeRef,
        ) -> AXError;
        fn AXUIElementCopyActionNames(el: AXUIElementRef, names: *mut CFArrayRef) -> AXError;
        fn AXUIElementPerformAction(el: AXUIElementRef, action: CFStringRef) -> AXError;
    }

    struct CfRef(CFTypeRef);

    impl CfRef {
        unsafe fn from_owned(ptr: CFTypeRef) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }

        unsafe fn retain(ptr: CFTypeRef) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(CFRetain(ptr)))
            }
        }

        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }

    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_str(s: &str) -> CfRef {
        unsafe {
            let p = CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                s.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                false,
            );
            CfRef::from_owned(p).expect("CFStringCreateWithBytes returned null")
        }
    }

    fn cf_to_string(r: CFTypeRef) -> Option<String> {
        if r.is_null() {
            return None;
        }
        unsafe {
            if CFGetTypeID(r) != CFStringGetTypeID() {
                return None;
            }
            let len = CFStringGetLength(r);
            let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
            let mut buf = vec![0u8; max_size.max(1) as usize];
            if CFStringGetCString(
                r,
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
            ) {
                let cstr = CStr::from_ptr(buf.as_ptr() as *const c_char);
                Some(cstr.to_string_lossy().into_owned())
            } else {
                None
            }
        }
    }

    fn copy_attr(el: AXUIElementRef, name: &str) -> Option<CfRef> {
        let attr = cf_str(name);
        let mut out: CFTypeRef = ptr::null();
        let rc = unsafe { AXUIElementCopyAttributeValue(el, attr.as_ptr(), &mut out) };
        if rc == K_AX_ERROR_SUCCESS {
            unsafe { CfRef::from_owned(out) }
        } else {
            None
        }
    }

    fn get_str(el: AXUIElementRef, name: &str) -> String {
        copy_attr(el, name)
            .and_then(|v| cf_to_string(v.as_ptr()))
            .unwrap_or_default()
    }

    fn get_bool(el: AXUIElementRef, name: &str, default: bool) -> bool {
        let Some(v) = copy_attr(el, name) else {
            return default;
        };
        unsafe {
            if CFGetTypeID(v.as_ptr()) == CFBooleanGetTypeID() {
                CFBooleanGetValue(v.as_ptr())
            } else {
                default
            }
        }
    }

    fn get_actions(el: AXUIElementRef) -> Vec<String> {
        let mut arr: CFArrayRef = ptr::null();
        let rc = unsafe { AXUIElementCopyActionNames(el, &mut arr) };
        if rc != K_AX_ERROR_SUCCESS || arr.is_null() {
            return Vec::new();
        }
        let guard = unsafe { CfRef::from_owned(arr) }.unwrap();
        let mut out = Vec::new();
        unsafe {
            let count = CFArrayGetCount(guard.as_ptr());
            for i in 0..count {
                let item = CFArrayGetValueAtIndex(guard.as_ptr(), i);
                if let Some(s) = cf_to_string(item) {
                    out.push(s);
                }
            }
        }
        out
    }

    fn perform_action(el: AXUIElementRef, action: &str) -> bool {
        let act = cf_str(action);
        unsafe { AXUIElementPerformAction(el, act.as_ptr()) == K_AX_ERROR_SUCCESS }
    }

    fn set_str_attr(el: AXUIElementRef, attr_name: &str, value: &str) -> bool {
        let attr = cf_str(attr_name);
        let val = cf_str(value);
        unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), val.as_ptr()) == K_AX_ERROR_SUCCESS }
    }

    fn set_bool_attr(el: AXUIElementRef, attr_name: &str, flag: bool) -> bool {
        let attr = cf_str(attr_name);
        unsafe {
            let b = if flag { kCFBooleanTrue } else { kCFBooleanFalse };
            AXUIElementSetAttributeValue(el, attr.as_ptr(), b) == K_AX_ERROR_SUCCESS
        }
    }

    fn array_children(el: AXUIElementRef, attr_name: &str) -> Vec<CfRef> {
        let Some(arr) = copy_attr(el, attr_name) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        unsafe {
            if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
                return out;
            }
            let cnt = CFArrayGetCount(arr.as_ptr());
            for i in 0..cnt {
                let item = CFArrayGetValueAtIndex(arr.as_ptr(), i);
                if let Some(retained) = CfRef::retain(item) {
                    out.push(retained);
                }
            }
        }
        out
    }

    fn walk_ax<F>(root: AXUIElementRef, skip_outline: bool, max_depth: usize, max_nodes: usize, visit: &mut F)
    where
        F: FnMut(AXUIElementRef, &str, usize) -> bool,
    {
        let mut stack: Vec<(CfRef, usize)> = Vec::new();
        if let Some(r) = unsafe { CfRef::retain(root) } {
            stack.push((r, 0));
        }
        let mut seen = 0usize;
        while let Some((el, depth)) = stack.pop() {
            if seen >= max_nodes {
                break;
            }
            seen += 1;
            let role = get_str(el.as_ptr(), "AXRole");
            if skip_outline && role == "AXOutline" {
                continue;
            }
            if visit(el.as_ptr(), &role, depth) {
                break;
            }
            if depth >= max_depth {
                continue;
            }
            let children = array_children(el.as_ptr(), "AXChildren");
            for child in children.into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }

    fn find_element<F>(root: AXUIElementRef, skip_outline: bool, max_depth: usize, mut pred: F) -> Option<CfRef>
    where
        F: FnMut(AXUIElementRef, &str) -> bool,
    {
        let mut found: Option<CfRef> = None;
        walk_ax(root, skip_outline, max_depth, MAX_WALK_NODES, &mut |el, role, _| {
            if pred(el, role) {
                found = unsafe { CfRef::retain(el) };
                return true;
            }
            false
        });
        found
    }

    fn app_el(pid: i32) -> Option<CfRef> {
        unsafe {
            let p = AXUIElementCreateApplication(pid);
            let r = CfRef::from_owned(p)?;
            AXUIElementSetMessagingTimeout(r.as_ptr(), 3.0);
            Some(r)
        }
    }

    fn normalize_window_title(raw: &str) -> String {
        let s = raw.trim();
        if s == "Gemini" {
            return String::new();
        }
        for prefix in ["Gemini - ", "Gemini — ", "Gemini – ", "Gemini: "] {
            if let Some(rest) = s.strip_prefix(prefix) {
                return rest.trim().to_string();
            }
        }
        s.to_string()
    }

    fn find_main_window(app: AXUIElementRef) -> Option<CfRef> {
        let wins = array_children(app, "AXWindows");
        let mut fallback: Option<CfRef> = None;
        for w in wins {
            let sub = get_str(w.as_ptr(), "AXSubrole");
            let ident = get_str(w.as_ptr(), "AXIdentifier").to_ascii_lowercase();
            let title = get_str(w.as_ptr(), "AXTitle");
            if sub == "AXSystemDialog" || ident.contains("minichat") || ident.contains("overlay") {
                continue;
            }
            if sub == "AXStandardWindow" && !title.trim().is_empty() {
                return Some(w);
            }
            if sub == "AXStandardWindow" && fallback.is_none() {
                fallback = Some(w);
            }
        }
        fallback
    }

    fn ensure_main_window(pid: i32) -> Option<CfRef> {
        let app = app_el(pid)?;
        if let Some(w) = find_main_window(app.as_ptr()) {
            return Some(w);
        }
        // Try File -> Open App silently via AXMenuBar
        if let Some(mb) = copy_attr(app.as_ptr(), "AXMenuBar") {
            if let Some(open_item) = find_element(mb.as_ptr(), false, 5, |el, role| {
                if role != "AXMenuItem" {
                    return false;
                }
                let t = get_str(el, "AXTitle").trim().to_ascii_lowercase();
                t == "打开应用" || t == "open app"
            }) {
                perform_action(open_item.as_ptr(), "AXPress");
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(w) = find_main_window(app.as_ptr()) {
                return Some(w);
            }
            thread::sleep(Duration::from_millis(80));
        }
        None
    }

    fn find_composer(win: AXUIElementRef) -> Option<CfRef> {
        let named = find_element(win, true, 14, |el, role| {
            if role != "AXTextArea" {
                return false;
            }
            let d = get_str(el, "AXDescription").to_ascii_lowercase();
            [
                "问问 gemini",
                "分配任务",
                "描述任务",
                "接下来做什么",
                "ask gemini",
                "assign a task",
                "describe a task",
                "message gemini",
                "what’s next",
                "what's next",
            ]
            .iter()
            .any(|tok| d.contains(tok))
        });
        if named.is_some() {
            return named;
        }
        find_element(win, true, 14, |_el, role| role == "AXTextArea")
    }

    fn is_send_button(el: AXUIElementRef, role: &str) -> bool {
        if role != "AXButton" {
            return false;
        }
        let ident = get_str(el, "AXIdentifier");
        if matches!(
            ident.as_str(),
            "mic_button"
                | "stc_button"
                | "sidebar_toggle"
                | "sidebar_header_search"
                | "tempChat_button"
                | "collapse_button"
                | "tab_stop_model_selector"
        ) {
            return false;
        }
        if ident == "send_button" {
            return get_bool(el, "AXEnabled", true);
        }
        let desc = get_str(el, "AXDescription").trim().to_ascii_lowercase();
        let title = get_str(el, "AXTitle").trim().to_ascii_lowercase();
        if matches!(desc.as_str(), "提交" | "发送" | "submit" | "send" | "send message")
            || matches!(title.as_str(), "提交" | "发送" | "submit" | "send" | "send message")
        {
            return get_bool(el, "AXEnabled", true);
        }
        false
    }

    fn is_stop_button(el: AXUIElementRef, role: &str) -> bool {
        if role != "AXButton" {
            return false;
        }
        let ident = get_str(el, "AXIdentifier");
        if matches!(ident.as_str(), "stop_button" | "AGENT_WORK_PANE_STOP_BUTTON") {
            return true;
        }
        let desc = get_str(el, "AXDescription").trim().to_ascii_lowercase();
        let title = get_str(el, "AXTitle").trim().to_ascii_lowercase();
        matches!(
            desc.as_str(),
            "停止" | "停止回答" | "stop" | "stop response" | "stop generating"
        ) || matches!(
            title.as_str(),
            "停止" | "停止回答" | "stop" | "stop response" | "stop generating"
        ) || desc.contains("停止回答")
            || desc.contains("stop response")
            || desc.contains("stop generating")
    }

    fn parse_sidebar_label(raw: &str) -> ConversationItem {
        let mut text = raw.trim().to_string();
        let mut pinned = false;
        for suffix in ["，已固定", ", Pinned"] {
            if let Some(head) = text.strip_suffix(suffix) {
                pinned = true;
                text = head.trim().to_string();
                break;
            }
        }
        let mut badge: Option<String> = None;
        for (needle, tag) in [
            ("需要注意", "needs_attention"),
            ("Needs attention", "needs_attention"),
            ("进行中", "in_progress"),
            ("In progress", "in_progress"),
            ("准备就绪", "ready"),
            ("Ready", "ready"),
        ] {
            for sep in ["，", ", ", ","] {
                let tail = format!("{sep}{needle}");
                if let Some(head) = text.strip_suffix(&tail) {
                    badge = Some(tag.to_string());
                    text = head
                        .trim()
                        .trim_start_matches('“')
                        .trim_end_matches('”')
                        .trim_matches('"')
                        .trim()
                        .to_string();
                    break;
                }
            }
            if badge.is_some() {
                break;
            }
        }
        ConversationItem {
            title: text,
            badge,
            pinned,
        }
    }

    fn ensure_sidebar_outline(win: AXUIElementRef) -> Option<CfRef> {
        if let Some(outline) = find_element(win, false, 10, |_el, r| r == "AXOutline") {
            return Some(outline);
        }
        if let Some(toggle) = find_element(win, false, 8, |el, r| {
            r == "AXButton" && get_str(el, "AXIdentifier") == "sidebar_toggle"
        }) {
            perform_action(toggle.as_ptr(), "AXPress");
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Some(outline) = find_element(win, false, 10, |_el, r| r == "AXOutline") {
                    return Some(outline);
                }
                thread::sleep(Duration::from_millis(60));
            }
        }
        None
    }

    fn sidebar_buttons(outline: AXUIElementRef) -> Vec<(CfRef, ConversationItem)> {
        let mut rows = array_children(outline, "AXRows");
        if rows.is_empty() {
            rows = array_children(outline, "AXChildren");
        }
        let mut out = Vec::new();
        let mut seen_filter = false;
        for row in rows {
            let is_filter = find_element(row.as_ptr(), false, 4, |el, _| {
                get_str(el, "AXIdentifier") == "sidebar.taskFilterMenu"
            })
            .is_some();
            if is_filter {
                seen_filter = true;
                continue;
            }
            if let Some(btn) = find_element(row.as_ptr(), false, 4, |_el, r| r == "AXButton") {
                let desc = get_str(btn.as_ptr(), "AXDescription");
                let title = get_str(btn.as_ptr(), "AXTitle");
                let raw = if !desc.trim().is_empty() { desc } else { title };
                if raw.trim().is_empty() {
                    continue;
                }
                let parsed = parse_sidebar_label(&raw);
                let actions = get_actions(btn.as_ptr());
                let has_menu = actions.iter().any(|a| a == "AXShowMenu");
                if SIDEBAR_STATIC.contains(&parsed.title.as_str()) && !has_menu {
                    continue;
                }
                if seen_filter || has_menu {
                    out.push((btn, parsed));
                }
            }
        }
        out
    }

    fn open_conversation_by_title(pid: i32, target: &str) -> Result<(), String> {
        let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
        let cur = normalize_window_title(&get_str(win.as_ptr(), "AXTitle"));
        if cur == target {
            return Ok(());
        }
        let mut pressed = false;
        if let Some(outline) = ensure_sidebar_outline(win.as_ptr()) {
            for (btn, item) in sidebar_buttons(outline.as_ptr()) {
                if item.title == target {
                    pressed = perform_action(btn.as_ptr(), "AXPress");
                    break;
                }
            }
        }
        if !pressed {
            if let Some(app) = app_el(pid) {
                if let Some(mb) = copy_attr(app.as_ptr(), "AXMenuBar") {
                    if let Some(item) = find_element(mb.as_ptr(), false, 5, |el, r| {
                        r == "AXMenuItem" && get_str(el, "AXTitle").trim() == target
                    }) {
                        pressed = perform_action(item.as_ptr(), "AXPress");
                    }
                }
            }
        }
        if !pressed {
            return Err(format!("conversation `{target}` not found in Gemini.app sidebar/menubar"));
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(w2) = ensure_main_window(pid) {
                if normalize_window_title(&get_str(w2.as_ptr(), "AXTitle")) == target {
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(80));
        }
        Err(format!("timed out waiting for Gemini.app to switch to `{target}`"))
    }

    fn press_new_chat(pid: i32) -> Result<(), String> {
        let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
        let mut triggered = false;
        if let Some(btn) = find_element(win.as_ptr(), false, 10, |el, r| {
            if r != "AXButton" {
                return false;
            }
            let d = get_str(el, "AXDescription");
            let t = get_str(el, "AXTitle");
            let id = get_str(el, "AXIdentifier").to_ascii_lowercase();
            matches!(d.trim(), "发起新对话" | "New chat" | "New Chat")
                || matches!(t.trim(), "发起新对话" | "New chat" | "New Chat")
                || matches!(id.as_str(), "new-chat" | "new_chat" | "actions_bar_new_chat")
        }) {
            if !get_bool(btn.as_ptr(), "AXEnabled", true) {
                return Ok(()); // Already on a fresh chat
            }
            triggered = perform_action(btn.as_ptr(), "AXPress");
        }
        if !triggered {
            if let Some(app) = app_el(pid) {
                if let Some(mb) = copy_attr(app.as_ptr(), "AXMenuBar") {
                    if let Some(item) = find_element(mb.as_ptr(), false, 4, |el, r| {
                        r == "AXMenuItem"
                            && matches!(get_str(el, "AXTitle").trim(), "发起新对话" | "New chat" | "New Chat")
                    }) {
                        if !get_bool(item.as_ptr(), "AXEnabled", true) {
                            return Ok(());
                        }
                        triggered = perform_action(item.as_ptr(), "AXPress");
                    }
                }
            }
        }
        if !triggered {
            return Err("could not locate New Chat button in Gemini.app".to_string());
        }
        thread::sleep(Duration::from_millis(250));
        Ok(())
    }

    fn select_mode(pid: i32, mode: GeminiMode) -> Result<(), String> {
        let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
        let want_task = mode == GeminiMode::Task;
        let btn = find_element(win.as_ptr(), true, 12, |el, r| {
            if r != "AXButton" {
                return false;
            }
            let id = get_str(el, "AXIdentifier");
            let d = get_str(el, "AXDescription");
            let t = get_str(el, "AXTitle");
            if want_task {
                id == "chat-input-mode-assign"
                    || matches!(d.trim(), "任务" | "Task")
                    || matches!(t.trim(), "任务" | "Task")
            } else {
                id == "chat-input-mode-chat"
                    || matches!(d.trim(), "对话" | "Chat")
                    || matches!(t.trim(), "对话" | "Chat")
            }
        });
        if let Some(b) = btn {
            if !get_bool(b.as_ptr(), "AXSelected", false) {
                perform_action(b.as_ptr(), "AXPress");
                thread::sleep(Duration::from_millis(180));
            }
        }
        Ok(())
    }

    #[derive(Debug, Clone)]
    struct PollState {
        window_title: String,
        busy: bool,
        needs_attention: bool,
        has_copy: bool,
        chunks: Vec<String>,
    }

    fn poll_conversation(win: AXUIElementRef) -> PollState {
        let window_title = normalize_window_title(&get_str(win, "AXTitle"));
        let mut busy = false;
        let mut needs_attention = false;
        let mut has_copy = false;
        let mut chunks: Vec<String> = Vec::new();

        walk_ax(win, true, MAX_WALK_DEPTH, MAX_WALK_NODES, &mut |el, role, _| {
            if matches!(
                role,
                "AXTextArea" | "AXTextField" | "AXSearchField" | "AXMenuBar" | "AXToolbar"
            ) {
                return false;
            }
            let ident = get_str(el, "AXIdentifier");
            let desc = get_str(el, "AXDescription");
            let title = get_str(el, "AXTitle");

            if CONFIRMATION_CARD_IDS.iter().any(|c| ident.contains(c)) {
                needs_attention = true;
            }
            if is_stop_button(el, role) {
                busy = true;
                return false;
            }

            let mut extract = false;
            if role == "AXButton" {
                let dl = desc.trim().to_ascii_lowercase();
                let tl = title.trim().to_ascii_lowercase();
                if ident == "copy-button"
                    || matches!(dl.as_str(), "拷贝" | "copy" | "copy response")
                    || matches!(tl.as_str(), "拷贝" | "copy" | "copy response")
                {
                    has_copy = true;
                } else if ident == "copy-button-copy-button" {
                    extract = true;
                }
            } else if matches!(role, "AXHeading" | "AXStaticText" | "AXWebArea") {
                extract = true;
            } else if role == "AXGroup" {
                let v = get_str(el, "AXValue");
                if v.contains("Generating your response") || v.contains("正在生成回答") {
                    busy = true;
                }
            }

            if extract {
                let ax_val = get_str(el, "AXValue");
                let raw = if !desc.is_empty() && desc.len() > ax_val.len() {
                    desc
                } else if !ax_val.is_empty() {
                    ax_val
                } else if !desc.is_empty() {
                    desc
                } else {
                    title
                };
                let s = raw.trim();
                if !s.is_empty()
                    && !CHROME_TEXTS.contains(&s)
                    && !s.ends_with("，想聊点什么？")
                    && !s.starts_with("Hi ")
                    && !s.contains("what’s on your mind?")
                    && !s.contains("what's on your mind?")
                {
                    if s.contains("Generating your response") || s.contains("正在生成回答") {
                        busy = true;
                    } else if chunks.last().map(String::as_str) != Some(s) {
                        chunks.push(s.to_string());
                    }
                }
            }
            false
        });

        PollState {
            window_title,
            busy,
            needs_attention,
            has_copy,
            chunks,
        }
    }

    /// Extract only the newly appended assistant response chunks relative to the pre-send snapshot.
    fn extract_new_reply(baseline: &[String], prompt: &str, current: &[String]) -> String {
        let mut common = 0usize;
        while common < baseline.len() && common < current.len() && baseline[common] == current[common] {
            common += 1;
        }
        let prompt_trimmed = prompt.trim();
        let prompt_head: String = prompt_trimmed.chars().take(48).collect();
        let mut parts: Vec<&str> = Vec::new();
        let mut skipped_user_echo = false;
        for chunk in &current[common..] {
            let c = chunk.trim();
            if c.is_empty() {
                continue;
            }
            if !skipped_user_echo
                && (c == prompt_trimmed
                    || (!prompt_head.is_empty() && c.starts_with(&prompt_head) && parts.is_empty()))
            {
                skipped_user_echo = true;
                continue;
            }
            parts.push(c);
        }
        parts.join("\n\n")
    }

    fn write_and_submit(pid: i32, prompt: &str) -> Result<(), String> {
        let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
        let ta = find_composer(win.as_ptr()).ok_or_else(|| "Gemini.app input box not found".to_string())?;
        set_bool_attr(ta.as_ptr(), "AXFocused", true);
        if !set_str_attr(ta.as_ptr(), "AXValue", prompt) {
            return Err("AXUIElementSetAttributeValue(AXValue) failed on Gemini.app composer".to_string());
        }
        let actual = get_str(ta.as_ptr(), "AXValue");
        let prefix: String = prompt.chars().take(24).collect();
        if actual.is_empty() || (!prefix.is_empty() && !actual.starts_with(&prefix)) {
            return Err("composer text verification failed after AXValue injection".to_string());
        }

        let deadline = Instant::now() + Duration::from_millis(1800);
        let mut pressed = false;
        while Instant::now() < deadline {
            if let Some(btn) = find_element(win.as_ptr(), true, 14, is_send_button) {
                if perform_action(btn.as_ptr(), "AXPress") {
                    pressed = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(60));
        }
        if !pressed {
            return Err("Send button not found or disabled in Gemini.app".to_string());
        }
        Ok(())
    }

    pub fn find_gemini_pid() -> Option<i32> {
        let out = Command::new("pgrep").args(["-x", "Gemini"]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|ln| ln.trim().parse::<i32>().ok())
    }

    pub fn gemini_app_version() -> Option<String> {
        for plist in [
            "/Applications/Gemini.app/Contents/Info.plist",
            &format!(
                "{}/Applications/Gemini.app/Contents/Info.plist",
                std::env::var("HOME").unwrap_or_default()
            ),
        ] {
            let out = Command::new("defaults")
                .args(["read", plist, "CFBundleShortVersionString"])
                .output()
                .ok();
            if let Some(o) = out {
                if o.status.success() {
                    let v = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    pub fn dump_ax_tree(max_depth: usize) -> Result<String, String> {
        if unsafe { !AXIsProcessTrusted() } {
            return Err("macOS Accessibility permission not granted to this binary".into());
        }
        let pid = find_gemini_pid().ok_or_else(|| "Gemini.app is not running".to_string())?;
        let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
        let mut lines = Vec::new();
        walk_ax(win.as_ptr(), false, max_depth, 800, &mut |el, role, depth| {
            let id = get_str(el, "AXIdentifier");
            let title = get_str(el, "AXTitle");
            let desc = get_str(el, "AXDescription");
            let val = get_str(el, "AXValue");
            let indent = "  ".repeat(depth);
            let mut meta = Vec::new();
            if !id.is_empty() {
                meta.push(format!("id={id:?}"));
            }
            if !title.is_empty() {
                meta.push(format!("title={:?}", title.chars().take(60).collect::<String>()));
            }
            if !desc.is_empty() {
                meta.push(format!("desc={:?}", desc.chars().take(60).collect::<String>()));
            }
            if !val.is_empty() {
                meta.push(format!("val={:?}", val.chars().take(60).collect::<String>()));
            }
            lines.push(format!("{indent}{role} {}", meta.join(" ")));
            false
        });
        Ok(lines.join("\n"))
    }

    pub fn probe_ax_selectors() -> AxProbeReport {
        let tested_version = CompatBaseline::embedded().tested_gemini_version;
        let version = gemini_app_version();
        let version_drift = version
            .as_deref()
            .map(|v| !tested_version.is_empty() && v != tested_version)
            .unwrap_or(false);

        if unsafe { !AXIsProcessTrusted() } {
            return AxProbeReport {
                ok: false,
                gemini_version: version,
                tested_version,
                version_drift,
                selectors: Vec::new(),
                failed_selectors: vec!["accessibility_permission".to_string()],
                error: Some("macOS Accessibility permission not granted".to_string()),
            };
        }
        let Some(pid) = find_gemini_pid() else {
            return AxProbeReport {
                ok: false,
                gemini_version: version,
                tested_version,
                version_drift,
                selectors: Vec::new(),
                failed_selectors: vec!["gemini_process".to_string()],
                error: Some("Gemini.app is not running".to_string()),
            };
        };
        let Some(win) = ensure_main_window(pid) else {
            return AxProbeReport {
                ok: false,
                gemini_version: version,
                tested_version,
                version_drift,
                selectors: vec![SelectorProbe {
                    name: "main_window".to_string(),
                    found: false,
                    detail: None,
                }],
                failed_selectors: vec!["main_window".to_string()],
                error: Some("Gemini.app main AXStandardWindow not found".to_string()),
            };
        };

        let mut selectors = Vec::new();
        let win_title = normalize_window_title(&get_str(win.as_ptr(), "AXTitle"));
        selectors.push(SelectorProbe {
            name: "main_window".to_string(),
            found: true,
            detail: Some(win_title),
        });

        let has_outline = find_element(win.as_ptr(), false, 10, |_el, r| r == "AXOutline").is_some()
            || find_element(win.as_ptr(), false, 8, |el, r| {
                r == "AXButton" && get_str(el, "AXIdentifier") == "sidebar_toggle"
            })
            .is_some();
        selectors.push(SelectorProbe {
            name: "sidebar_or_toggle".to_string(),
            found: has_outline,
            detail: None,
        });

        let has_new_chat = find_element(win.as_ptr(), false, 10, |el, r| {
            r == "AXButton"
                && (matches!(get_str(el, "AXDescription").trim(), "发起新对话" | "New chat" | "New Chat")
                    || matches!(get_str(el, "AXTitle").trim(), "发起新对话" | "New chat" | "New Chat")
                    || matches!(
                        get_str(el, "AXIdentifier").to_ascii_lowercase().as_str(),
                        "new-chat" | "new_chat" | "actions_bar_new_chat"
                    ))
        })
        .is_some();
        selectors.push(SelectorProbe {
            name: "new_chat_button".to_string(),
            found: has_new_chat,
            detail: None,
        });

        let composer = find_composer(win.as_ptr());
        selectors.push(SelectorProbe {
            name: "composer_textarea".to_string(),
            found: composer.is_some(),
            detail: composer.as_ref().map(|el| get_str(el.as_ptr(), "AXDescription")),
        });

        let has_task_mode = find_element(win.as_ptr(), true, 12, |el, r| {
            r == "AXButton"
                && (get_str(el, "AXIdentifier") == "chat-input-mode-assign"
                    || matches!(get_str(el, "AXDescription").trim(), "任务" | "Task")
                    || matches!(get_str(el, "AXTitle").trim(), "任务" | "Task"))
        })
        .is_some();
        selectors.push(SelectorProbe {
            name: "task_mode_button".to_string(),
            found: has_task_mode,
            detail: None,
        });

        let has_send_or_stop = find_element(win.as_ptr(), true, 14, |el, r| {
            r == "AXButton"
                && (get_str(el, "AXIdentifier") == "send_button"
                    || is_stop_button(el, r)
                    || matches!(
                        get_str(el, "AXDescription").trim().to_ascii_lowercase().as_str(),
                        "提交" | "发送" | "submit" | "send" | "send message"
                    ))
        })
        .is_some();
        selectors.push(SelectorProbe {
            name: "send_or_stop_button".to_string(),
            found: has_send_or_stop,
            detail: None,
        });

        // Required selectors: main_window + composer_textarea + sidebar_or_toggle
        let failed: Vec<String> = selectors
            .iter()
            .filter(|s| !s.found && matches!(s.name.as_str(), "main_window" | "composer_textarea" | "sidebar_or_toggle"))
            .map(|s| s.name.clone())
            .collect();

        AxProbeReport {
            ok: failed.is_empty(),
            gemini_version: version,
            tested_version,
            version_drift,
            selectors,
            failed_selectors: failed,
            error: None,
        }
    }

    pub struct LocalMacBackend {
        turn_lock: Mutex<()>,
    }

    impl LocalMacBackend {
        pub fn new() -> Self {
            Self {
                turn_lock: Mutex::new(()),
            }
        }
    }

    impl DesktopBackend for LocalMacBackend {
        fn backend_label(&self) -> String {
            "macOS Native AX".to_string()
        }

        fn health(&self) -> Result<HealthReport, String> {
            let ax_trusted = unsafe { AXIsProcessTrusted() };
            let version = gemini_app_version();
            let pid = find_gemini_pid();
            let gemini_running = pid.is_some();
            let window_title = if ax_trusted {
                pid.and_then(|p| ensure_main_window(p))
                    .map(|w| normalize_window_title(&get_str(w.as_ptr(), "AXTitle")))
                    .filter(|s| !s.is_empty())
            } else {
                None
            };

            let (ready, stage, message, fix) = if version.is_none() && !gemini_running {
                (
                    false,
                    "gemini_not_installed",
                    "Gemini.app is not installed in /Applications.",
                    Some("Install with `brew install --cask google-gemini` and sign in.".to_string()),
                )
            } else if !ax_trusted {
                (
                    false,
                    "accessibility_permission",
                    "macOS Accessibility permission is required for gemini-desktop-acp.",
                    Some(
                        "Open System Settings -> Privacy & Security -> Accessibility and allow this binary (or your terminal/T3 app)."
                            .to_string(),
                    ),
                )
            } else if !gemini_running {
                (
                    false,
                    "gemini_not_running",
                    "Gemini.app is installed but not currently running.",
                    Some("Launch `/Applications/Gemini.app` and sign in to your Google subscription account.".to_string()),
                )
            } else {
                (true, "ok", "Gemini.app native AX bridge is ready.", None)
            };

            let tested_version = CompatBaseline::embedded().tested_gemini_version;
            let version_drift = version
                .as_deref()
                .map(|v| !tested_version.is_empty() && v != tested_version)
                .unwrap_or(false);

            Ok(HealthReport {
                ready,
                mode: "local".to_string(),
                stage: stage.to_string(),
                ax_trusted,
                gemini_running,
                gemini_version: version,
                tested_version,
                version_drift,
                window_title,
                worker_hostname: Some(hostname()),
                worker_last_seen: Some(Utc::now().to_rfc3339()),
                worker_busy: false,
                message: message.to_string(),
                fix,
            })
        }

        fn list_conversations(&self) -> Result<Vec<ConversationItem>, String> {
            if unsafe { !AXIsProcessTrusted() } {
                return Err("Accessibility permission not granted".into());
            }
            let pid = find_gemini_pid().ok_or_else(|| "Gemini.app is not running".to_string())?;
            let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window not found".to_string())?;
            let mut items = Vec::new();
            if let Some(outline) = ensure_sidebar_outline(win.as_ptr()) {
                for (_btn, parsed) in sidebar_buttons(outline.as_ptr()) {
                    if !parsed.title.is_empty() && !items.iter().any(|x: &ConversationItem| x.title == parsed.title) {
                        items.push(parsed);
                    }
                }
            }
            Ok(items)
        }

        fn run_turn(
            &self,
            req: &TurnRequest,
            cancel: &Arc<AtomicBool>,
            on_delta: DeltaCallback<'_>,
            on_status: StatusCallback<'_>,
        ) -> Result<TurnOutcome, String> {
            let _guard = self.turn_lock.lock().map_err(|_| "turn lock poisoned".to_string())?;

            if unsafe { !AXIsProcessTrusted() } {
                return Ok(TurnOutcome {
                    task_id: req.task_id.clone(),
                    status: TurnStatus::Failed,
                    conversation_title: req.conversation_title.clone(),
                    text: String::new(),
                    error: Some("ax_not_trusted".to_string()),
                    fix: Some(
                        "Grant Accessibility permission to gemini-desktop-acp in System Settings -> Privacy & Security -> Accessibility."
                            .to_string(),
                    ),
                    completed_at: Utc::now().to_rfc3339(),
                });
            }

            let Some(pid) = find_gemini_pid() else {
                return Ok(TurnOutcome {
                    task_id: req.task_id.clone(),
                    status: TurnStatus::Failed,
                    conversation_title: req.conversation_title.clone(),
                    text: String::new(),
                    error: Some("gemini_not_running".to_string()),
                    fix: Some("Open /Applications/Gemini.app and sign in.".to_string()),
                    completed_at: Utc::now().to_rfc3339(),
                });
            };

            if let Some(existing) = req.conversation_title.as_deref().filter(|s| !s.is_empty()) {
                on_status(&format!("Switching to Gemini conversation `{existing}`"));
                open_conversation_by_title(pid, existing)?;
            } else {
                on_status(&format!("Starting new Gemini {} conversation", req.mode.label()));
                press_new_chat(pid)?;
                select_mode(pid, req.mode)?;
            }

            let baseline = {
                let win = ensure_main_window(pid).ok_or_else(|| "Gemini.app main window disappeared".to_string())?;
                poll_conversation(win.as_ptr()).chunks
            };

            on_status("Submitting prompt to Gemini.app");
            write_and_submit(pid, &req.prompt)?;

            let start = Instant::now();
            let timeout = Duration::from_secs(900);
            let mut last_emitted = String::new();
            let mut last_change = Instant::now();
            let mut saw_busy = false;
            let mut resolved_title = req.conversation_title.clone();

            loop {
                if cancel.load(Ordering::Relaxed) {
                    // Best-effort press Stop button if Gemini is still generating
                    if let Some(win) = ensure_main_window(pid) {
                        if let Some(stop) = find_element(win.as_ptr(), true, 14, is_stop_button) {
                            perform_action(stop.as_ptr(), "AXPress");
                        }
                    }
                    return Ok(TurnOutcome {
                        task_id: req.task_id.clone(),
                        status: TurnStatus::Cancelled,
                        conversation_title: resolved_title,
                        text: last_emitted,
                        error: None,
                        fix: None,
                        completed_at: Utc::now().to_rfc3339(),
                    });
                }

                let Some(win) = ensure_main_window(pid) else {
                    thread::sleep(Duration::from_millis(300));
                    continue;
                };
                let state = poll_conversation(win.as_ptr());
                if !state.window_title.is_empty() {
                    resolved_title = Some(state.window_title.clone());
                }
                if state.busy {
                    saw_busy = true;
                }

                let current_text = extract_new_reply(&baseline, &req.prompt, &state.chunks);
                if !current_text.is_empty() && current_text != last_emitted {
                    if let Some(suffix) = current_text.strip_prefix(&last_emitted) {
                        if !suffix.is_empty() {
                            on_delta(suffix);
                        }
                    } else if last_emitted.is_empty() {
                        on_delta(&current_text);
                    }
                    last_emitted = current_text;
                    last_change = Instant::now();
                }

                if state.needs_attention {
                    return Ok(TurnOutcome {
                        task_id: req.task_id.clone(),
                        status: TurnStatus::NeedsAttention,
                        conversation_title: resolved_title,
                        text: last_emitted,
                        error: Some("needs_attention".to_string()),
                        fix: Some("Gemini.app is waiting for your confirmation in its desktop window.".to_string()),
                        completed_at: Utc::now().to_rfc3339(),
                    });
                }

                let idle_for = last_change.elapsed();
                let elapsed = start.elapsed();
                let settled = !state.busy
                    && !last_emitted.is_empty()
                    && ((state.has_copy && idle_for >= Duration::from_millis(1200))
                        || (saw_busy && idle_for >= Duration::from_millis(1800))
                        || idle_for >= Duration::from_millis(3200));
                if settled {
                    return Ok(TurnOutcome {
                        task_id: req.task_id.clone(),
                        status: TurnStatus::Completed,
                        conversation_title: resolved_title,
                        text: last_emitted,
                        error: None,
                        fix: None,
                        completed_at: Utc::now().to_rfc3339(),
                    });
                }

                if elapsed >= timeout {
                    return Ok(TurnOutcome {
                        task_id: req.task_id.clone(),
                        status: TurnStatus::TimedOut,
                        conversation_title: resolved_title,
                        text: last_emitted,
                        error: Some("turn_timeout".to_string()),
                        fix: Some("Gemini.app did not finish within 15 minutes.".to_string()),
                        completed_at: Utc::now().to_rfc3339(),
                    });
                }

                thread::sleep(Duration::from_millis(300));
            }
        }
    }

    fn hostname() -> String {
        Command::new("hostname")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "macos".to_string())
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub struct LocalMacBackend;

    impl LocalMacBackend {
        pub fn new() -> Self {
            Self
        }
    }

    pub fn dump_ax_tree(_max_depth: usize) -> Result<String, String> {
        Err("`dump-ax` is only supported on macOS where Gemini.app runs locally.".to_string())
    }

    pub fn probe_ax_selectors() -> AxProbeReport {
        AxProbeReport {
            ok: false,
            gemini_version: None,
            tested_version: CompatBaseline::embedded().tested_gemini_version,
            version_drift: false,
            selectors: Vec::new(),
            failed_selectors: vec!["unsupported_os".to_string()],
            error: Some("`probe-ax` is only supported on macOS where Gemini.app runs locally.".to_string()),
        }
    }

    impl DesktopBackend for LocalMacBackend {
        fn backend_label(&self) -> String {
            "local (macOS only)".to_string()
        }

        fn health(&self) -> Result<HealthReport, String> {
            Ok(HealthReport {
                ready: false,
                mode: "local".to_string(),
                stage: "unsupported_os".to_string(),
                ax_trusted: false,
                gemini_running: false,
                gemini_version: None,
                tested_version: CompatBaseline::embedded().tested_gemini_version,
                version_drift: false,
                window_title: None,
                worker_hostname: None,
                worker_last_seen: None,
                worker_busy: false,
                message: "Google Gemini Desktop has no native Linux app; use `--backend bucket` to relay via an S3/Cloudflare R2 bucket to your macOS worker.".to_string(),
                fix: Some("Run `gemini-desktop-acp --backend bucket --bucket-config ~/.config/gemini-desktop-acp/bucket.conf`.".to_string()),
            })
        }

        fn list_conversations(&self) -> Result<Vec<ConversationItem>, String> {
            Err("local Gemini.app driver is macOS-only; use `--backend bucket` on Linux.".into())
        }

        fn run_turn(
            &self,
            _req: &TurnRequest,
            _cancel: &Arc<AtomicBool>,
            _on_delta: DeltaCallback<'_>,
            _on_status: StatusCallback<'_>,
        ) -> Result<TurnOutcome, String> {
            Err("local Gemini.app driver is macOS-only; use `--backend bucket` on Linux.".into())
        }
    }
}

pub use imp::{dump_ax_tree, probe_ax_selectors, LocalMacBackend};
