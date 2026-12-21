//! The JavaScript runtime plugins execute in (Boa).
//!
//! The JavaScript runtime. What it does:
//!
//! * No framework handle. The runtime is constructed with the plugin's data
//!   directory and nothing else, so it can run anywhere.
//! * Host events (notifications, UI registration) are recorded as a
//!   [`HostCall`] that the caller collects with
//!   [`PluginRuntimeSync::take_outbox`], rather than emitted from here.
//! * A plugin describes its interface as data (`super::ui::PluginUi`) rather
//!   than returning markup a renderer would interpret. `setUi` and
//!   `renderUi` parse and validate that descriptor here, at the boundary, so
//!   nothing downstream has to.
//! * Function names are validated before they are used to build a call
//!   expression. The old `call_function` interpolated the caller's string
//!   straight into `eval`, which was code injection into the host.
//!
//! `boa_engine::Context` is neither `Send` nor `Sync`, so a runtime lives for
//! one call on one thread: the async wrapper in `super::manager` creates it
//! inside `spawn_blocking`, runs the plugin, and drops it. That is also why
//! the outbox is a thread-local rather than shared state.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use boa_engine::{
    context::HostHooks, js_string, native_function::NativeFunction, object::ObjectInitializer,
    Context, JsArgs, JsNativeError, JsValue, Source,
};
use serde_json::Value as JsonValue;

use super::api::{Notification, NotificationKind};
use super::error::{PluginError, PluginResult};
use super::manifest::{Plugin, PluginPermission};
use super::ui::{self, PluginUi};

/// Cap on anything a plugin hands back through `JSON.stringify`.
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;

/// Loop iterations a single plugin call may run.
///
/// Boa is an interpreter with no preemption: without this a `while (true) {}`
/// in a plugin pins a worker thread forever and the only cure is killing the
/// application. Measured at roughly four seconds for an empty loop, which is
/// long enough for real work and short enough that a runaway plugin does not
/// look like a hang.
pub const MAX_LOOP_ITERATIONS: u64 = 2_000_000;
pub const MAX_RECURSION_DEPTH: usize = 400;

/// Values the interpreter's value stack may hold. This is boa's own default,
/// set explicitly so an engine upgrade cannot loosen it unnoticed.
pub const MAX_STACK_SIZE: usize = 1024;

/// Largest `ArrayBuffer` a plugin may allocate. Boa's default is 1.5 GiB.
pub const MAX_BUFFER_BYTES: u64 = 32 * 1024 * 1024;

/// Wall-clock budget of one call into a plugin (`execute`, `call`, a UI
/// event). Boa 0.19 has no interrupt, so this cannot stop pure JavaScript;
/// it is checked at every host API call, which then fails. See
/// [`check_deadline`].
pub const MAX_CALL_DURATION: Duration = Duration::from_secs(30);

/// Most bytes of an HTTP response a plugin may read.
pub const MAX_HTTP_RESPONSE_BYTES: usize = 5 * 1024 * 1024;
/// Most bytes a plugin may send as an HTTP request body.
pub const MAX_HTTP_REQUEST_BYTES: usize = 1024 * 1024;
/// Longest URL a plugin may request.
pub const MAX_URL_BYTES: usize = 8 * 1024;
/// Redirects followed for one request. Every hop is validated again.
pub const MAX_REDIRECTS: usize = 5;
/// Time allowed to open the TCP connection of one hop.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest file a plugin may write or read in one call.
pub const MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Longest relative path accepted by the file API.
pub const MAX_PATH_BYTES: usize = 1024;
/// Limits of the key/value store: one key, one value, and the whole file.
pub const MAX_STORAGE_KEY_BYTES: usize = 256;
pub const MAX_STORAGE_VALUE_BYTES: usize = 256 * 1024;
pub const MAX_STORAGE_TOTAL_BYTES: usize = 5 * 1024 * 1024;
/// Largest text a plugin may put on, or take from, the clipboard.
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
/// Cap for short arguments (titles, ids, methods) before they are clamped.
const MAX_SMALL_ARG_BYTES: usize = 64 * 1024;
/// Characters of one console line that reach the host's output.
const MAX_CONSOLE_CHARS: usize = 8 * 1024;

/// Host hooks for plugin contexts: only the buffer cap differs from boa's
/// defaults.
struct PluginHooks;

impl HostHooks for PluginHooks {
    fn max_buffer_size(&self, _context: &mut Context) -> u64 {
        MAX_BUFFER_BYTES
    }
}

static PLUGIN_HOOKS: PluginHooks = PluginHooks;

/// Something a plugin asked the host to do while it was running.
///
/// The plugin cannot do any of these itself; it can only ask, and the host
/// decides. Collected with [`PluginRuntimeSync::take_outbox`] after the call
/// returns, so a plugin cannot interleave with the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub enum HostCall {
    /// Show a toast.
    Notify(Notification),
    /// Replace the plugin's interface with this descriptor.
    SetUi(Box<PluginUi>),
    /// Ask for a plugin view to be opened.
    OpenTab { title: String },
    /// Message another plugin.
    Message { to: String, body: String },
}

thread_local! {
    /// Outbox for the runtime currently executing on this thread.
    ///
    /// A thread-local rather than a capture: Boa's native functions take
    /// `Copy` captures that must be traceable by its GC, and threading shared
    /// mutable state through that is far more machinery than a runtime that
    /// lives for one call on one thread needs.
    static OUTBOX: RefCell<Vec<HostCall>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// When the call currently running on this thread must be over.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn arm_deadline(budget: Duration) {
    DEADLINE.with(|d| d.set(Some(Instant::now() + budget)));
}

/// Time left in the current call, `None` when no call is being timed.
fn time_left() -> Option<Duration> {
    DEADLINE
        .with(|d| d.get())
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

/// Refuse a host API call once the plugin call it belongs to has used up
/// its wall-clock budget.
///
/// This is the only wall-clock guard available: boa_engine 0.19 offers no
/// interrupt and no instruction budget on the synchronous `eval` path, so
/// JavaScript that never calls the host is bounded by the loop and recursion
/// limits alone. What this does guarantee is that an overdue plugin can no
/// longer write files, reach the network or queue work for the host.
fn check_deadline() -> boa_engine::JsResult<()> {
    match time_left() {
        Some(left) if left.is_zero() => Err(JsNativeError::error()
            .with_message(format!(
                "Plugin call exceeded its time limit of {} seconds",
                MAX_CALL_DURATION.as_secs()
            ))
            .into()),
        _ => Ok(()),
    }
}

fn push_call(call: HostCall) {
    OUTBOX.with(|o| o.borrow_mut().push(call));
}

/// Enforce a manifest-declared permission at an API call site.
fn require_permission(granted: bool, permission: &str) -> boa_engine::JsResult<()> {
    check_deadline()?;
    if granted {
        Ok(())
    } else {
        Err(JsNativeError::error()
            .with_message(format!("Permission denied: {}", permission))
            .into())
    }
}

fn is_blocked_ipv4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0 // 0.0.0.0/8, "this network"
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10, carrier-grade NAT and VPN meshes
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24, protocol assignments
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15, benchmarking
}

/// An IPv4 address carried inside an IPv6 one (mapped, compatible, NAT64 or
/// 6to4), which would otherwise walk around the IPv4 rules.
fn embedded_ipv4(v6: &Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return Some(mapped);
    }
    let s = v6.segments();
    let low = || Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    // ::a.b.c.d (deprecated IPv4-compatible) and 64:ff9b::/96 (NAT64).
    if s[..6] == [0, 0, 0, 0, 0, 0] && (s[6] != 0 || s[7] > 1) {
        return Some(low());
    }
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(low());
    }
    // 2002:AABB:CCDD::/48 (6to4).
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        ));
    }
    None
}

/// Loopback, link-local, private, shared, multicast, unspecified and
/// broadcast addresses are off-limits for plugin HTTP requests (SSRF guard).
fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(inner) = embedded_ipv4(v6) {
                return is_blocked_ipv4(&inner);
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (segments[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (segments[0] & 0xffc0) == 0xfec0 // site-local fec0::/10
        }
    }
}

/// The production address rule, in the shape [`http_fetch`] takes it.
fn is_blocked_addr(addr: &SocketAddr) -> bool {
    is_blocked_ip(&addr.ip())
}

/// A URL that passed the guard, with the addresses it was checked against.
struct OutboundTarget {
    url: reqwest::Url,
    host: String,
    /// Every address the host resolved to; all of them passed the guard.
    addrs: Vec<SocketAddr>,
    /// True when `host` is a name, so the connection has to be pinned to
    /// `addrs` or a second DNS answer could differ from the checked one.
    is_domain: bool,
}

/// Parse and resolve a plugin-supplied URL, refusing anything that is not
/// http(s) or that resolves, even in part, to an address `blocked` rejects.
fn resolve_outbound(
    url: &str,
    blocked: &dyn Fn(&SocketAddr) -> bool,
) -> Result<OutboundTarget, String> {
    if url.len() > MAX_URL_BYTES {
        return Err(format!("URL is longer than {} bytes", MAX_URL_BYTES));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid URL: {}", e))?;

    match parsed.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("scheme '{}' not allowed (http/https only)", scheme)),
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();

    if host == "localhost" || host.ends_with(".localhost") {
        return Err("requests to localhost are not allowed".to_string());
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve host '{}': {}", host, e))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("host '{}' has no address", host));
    }

    for addr in &addrs {
        if blocked(addr) {
            return Err(format!(
                "host '{}' resolves to blocked address {} (loopback/link-local/private)",
                host,
                addr.ip()
            ));
        }
    }

    let is_domain = parsed.domain().is_some();
    Ok(OutboundTarget {
        url: parsed,
        host,
        addrs,
        is_domain,
    })
}

/// Validate that a plugin-supplied URL is http(s) and does not target a
/// loopback, link-local or private host (literal IP or via DNS).
pub fn validate_outbound_url(url: &str) -> Result<(), String> {
    resolve_outbound(url, &is_blocked_addr).map(|_| ())
}

/// What a plugin gets back from `httpRequest`.
#[derive(Debug)]
struct HttpReply {
    status: u16,
    body: String,
}

fn http_method(method: &str) -> reqwest::Method {
    match method.to_uppercase().as_str() {
        "POST" => reqwest::Method::POST,
        "PUT" => reqwest::Method::PUT,
        "DELETE" => reqwest::Method::DELETE,
        "PATCH" => reqwest::Method::PATCH,
        _ => reqwest::Method::GET,
    }
}

/// Perform one plugin HTTP request.
///
/// * Every hop, the first URL and each redirect target, goes through
///   [`resolve_outbound`]. The client itself never follows a redirect, so a
///   public URL cannot bounce the request to an internal address.
/// * A host name is pinned to the addresses that were validated, so a second
///   DNS answer (rebinding) cannot differ from the one that was checked.
/// * The whole exchange, redirects and body included, fits in `budget`.
/// * At most `max_bytes` of the body are read; a longer one is an error.
fn http_fetch(
    url: &str,
    method: &str,
    body: Option<String>,
    budget: Duration,
    max_bytes: usize,
    blocked: &dyn Fn(&SocketAddr) -> bool,
) -> Result<HttpReply, String> {
    let started = Instant::now();
    let mut method = http_method(method);
    let mut body = body;
    let mut url = url.to_string();

    for _hop in 0..=MAX_REDIRECTS {
        let target = resolve_outbound(&url, blocked)?;

        let left = budget.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err("timed out".to_string());
        }

        let mut builder = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(HTTP_CONNECT_TIMEOUT.min(left))
            .timeout(left);
        if target.is_domain {
            builder = builder.resolve_to_addrs(&target.host, &target.addrs);
        }
        let client = builder
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;

        let mut request = client.request(method.clone(), target.url.clone());
        if let Some(b) = &body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(b.clone());
        }
        let response = request.send().map_err(|e| e.to_string())?;
        let status = response.status();

        if status.is_redirection() {
            if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
                let location = location
                    .to_str()
                    .map_err(|_| "redirect location is not valid text".to_string())?;
                let next = target
                    .url
                    .join(location)
                    .map_err(|e| format!("invalid redirect location: {}", e))?;
                // As browsers do: 303 always, and 301/302 for anything but
                // GET, continue as a GET without the body.
                let code = status.as_u16();
                if code == 303 || ((code == 301 || code == 302) && method != reqwest::Method::GET) {
                    method = reqwest::Method::GET;
                    body = None;
                }
                url = next.to_string();
                continue;
            }
        }

        return Ok(HttpReply {
            status: status.as_u16(),
            body: read_capped(response, max_bytes)?,
        });
    }

    Err(format!("more than {} redirects", MAX_REDIRECTS))
}

/// Read a response body, refusing one longer than `max_bytes` rather than
/// buffering whatever the server chooses to send.
fn read_capped(response: reqwest::blocking::Response, max_bytes: usize) -> Result<String, String> {
    let too_large = || format!("response body is larger than {} bytes", max_bytes);

    if response
        .content_length()
        .is_some_and(|declared| declared > max_bytes as u64)
    {
        return Err(too_large());
    }

    let mut bytes = Vec::new();
    response
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read response body: {}", e))?;
    if bytes.len() > max_bytes {
        return Err(too_large());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Synchronous JavaScript runtime for one plugin.
pub struct PluginRuntimeSync {
    context: Context,
    plugin_id: String,
    /// Manifest permissions, as strings, for capture in native closures.
    permissions: HashSet<String>,
    data_dir: PathBuf,
    config_str: Option<String>,
    /// Wall-clock budget armed at the start of every call into the plugin.
    call_budget: Duration,
}

impl PluginRuntimeSync {
    /// `data_dir` is the plugin's own writable directory; it is created if
    /// absent and is the only path the file API can reach.
    pub fn new(plugin: &Plugin, data_dir: PathBuf) -> PluginResult<Self> {
        if !plugin.may_execute() {
            return Err(PluginError::ExecutionError(format!(
                "{} is disabled or not a JavaScript plugin",
                plugin.manifest.id
            )));
        }

        let mut context = Context::builder()
            .host_hooks(&PLUGIN_HOOKS)
            .build()
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        // Bound the interpreter before any plugin code can reach it.
        // Verified against boa_engine 0.19: `while (true) {}` in a plugin
        // ends with an error after a few seconds instead of pinning a worker
        // thread until the application is killed.
        context
            .runtime_limits_mut()
            .set_loop_iteration_limit(MAX_LOOP_ITERATIONS);
        context
            .runtime_limits_mut()
            .set_recursion_limit(MAX_RECURSION_DEPTH);
        context
            .runtime_limits_mut()
            .set_stack_size_limit(MAX_STACK_SIZE);

        std::fs::create_dir_all(&data_dir)?;

        let permissions: HashSet<String> = plugin
            .manifest
            .permissions
            .iter()
            .map(|p| p.as_str().to_string())
            .collect();

        // Start with an empty outbox: this thread may have run another
        // plugin before us.
        OUTBOX.with(|o| o.borrow_mut().clear());
        DEADLINE.with(|d| d.set(None));

        Ok(Self {
            context,
            plugin_id: plugin.manifest.id.clone(),
            permissions,
            data_dir,
            config_str: plugin.config.as_ref().map(|c| c.to_string()),
            call_budget: MAX_CALL_DURATION,
        })
    }

    fn has(&self, permission: PluginPermission) -> bool {
        self.permissions.contains(permission.as_str())
    }

    /// Everything the plugin asked the host to do, oldest first. Draining.
    pub fn take_outbox(&self) -> Vec<HostCall> {
        OUTBOX.with(|o| std::mem::take(&mut *o.borrow_mut()))
    }

    pub fn initialize(&mut self) -> PluginResult<()> {
        self.setup_console();
        self.setup_dbhive_api()?;
        Ok(())
    }

    fn setup_console(&mut self) {
        let plugin_id = self.plugin_id.clone();

        let console = ObjectInitializer::new(&mut self.context)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, plugin_id, ctx| {
                        check_deadline()?;
                        println!("[Plugin:{}] {}", plugin_id, join_args(args, ctx));
                        Ok(JsValue::undefined())
                    },
                    plugin_id.clone(),
                ),
                js_string!("log"),
                0,
            )
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, plugin_id, ctx| {
                        check_deadline()?;
                        eprintln!("[Plugin:{}] ERROR: {}", plugin_id, join_args(args, ctx));
                        Ok(JsValue::undefined())
                    },
                    plugin_id.clone(),
                ),
                js_string!("error"),
                0,
            )
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, plugin_id, ctx| {
                        check_deadline()?;
                        eprintln!("[Plugin:{}] WARN: {}", plugin_id, join_args(args, ctx));
                        Ok(JsValue::undefined())
                    },
                    plugin_id.clone(),
                ),
                js_string!("warn"),
                0,
            )
            .build();

        self.context
            .register_global_property(
                js_string!("console"),
                console,
                boa_engine::property::Attribute::all(),
            )
            .expect("registering console on a fresh context cannot fail");
    }

    fn setup_dbhive_api(&mut self) -> PluginResult<()> {
        let plugin_id = self.plugin_id.clone();
        let data_dir_str = self.data_dir.to_string_lossy().to_string();

        let can_write = self.has(PluginPermission::WriteFiles);
        let can_read = self.has(PluginPermission::ReadFiles);
        let can_clipboard = self.has(PluginPermission::AccessClipboard);
        let can_other_plugins = self.has(PluginPermission::AccessOtherPlugins);
        let can_notify = self.has(PluginPermission::ShowNotification);
        let can_modify_ui = self.has(PluginPermission::ModifyUi);
        let can_create_tab = self.has(PluginPermission::CreateTab);
        let can_network = self.has(PluginPermission::NetworkAccess);

        let config_str = self.config_str.clone();

        let internal = ObjectInitializer::new(&mut self.context)
            // showNotification(title, message, type)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, has_perm, ctx| {
                        require_permission(*has_perm, "ShowNotification")?;

                        let title = arg_string(args, 0, ctx, MAX_SMALL_ARG_BYTES, "title")?;
                        let message = arg_string(args, 1, ctx, MAX_SMALL_ARG_BYTES, "message")?;
                        let kind = NotificationKind::from_wire(&arg_string(
                            args,
                            2,
                            ctx,
                            MAX_SMALL_ARG_BYTES,
                            "type",
                        )?);

                        push_call(HostCall::Notify(Notification {
                            title: clamp(title, 200),
                            message: clamp(message, 1000),
                            kind,
                        }));
                        Ok(JsValue::Boolean(true))
                    },
                    can_notify,
                ),
                js_string!("showNotification"),
                3,
            )
            // setUi(descriptorJson): the declarative interface.
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, has_perm, ctx| {
                        require_permission(*has_perm, "ModifyUI")?;

                        let raw = arg_string(args, 0, ctx, MAX_RESULT_BYTES, "UI descriptor")?;
                        match PluginUi::parse(&raw) {
                            Ok(descriptor) => {
                                push_call(HostCall::SetUi(Box::new(descriptor)));
                                Ok(JsValue::Boolean(true))
                            }
                            // Report the reason to the plugin: a rejected
                            // descriptor is almost always a plugin bug, and
                            // silently dropping it is impossible to debug.
                            Err(e) => Err(JsNativeError::error()
                                .with_message(format!("UI rejected: {}", e))
                                .into()),
                        }
                    },
                    can_modify_ui,
                ),
                js_string!("setUi"),
                1,
            )
            // writeFile(path, content)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, (data_dir_str, has_perm), ctx| {
                        require_permission(*has_perm, "WriteFiles")?;

                        let path = arg_string(args, 0, ctx, MAX_PATH_BYTES, "path")?;
                        let content = arg_string(args, 1, ctx, MAX_FILE_BYTES, "file content")?;
                        let full_path = sandboxed(data_dir_str, &path)?;

                        if let Some(parent) = full_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        std::fs::write(&full_path, &content).map_err(|e| {
                            JsNativeError::error()
                                .with_message(format!("Failed to write file: {}", e))
                        })?;
                        Ok(JsValue::Boolean(true))
                    },
                    (data_dir_str.clone(), can_write),
                ),
                js_string!("writeFile"),
                2,
            )
            // readFile(path)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, (data_dir_str, has_perm), ctx| {
                        require_permission(*has_perm, "ReadFiles")?;

                        let path = arg_string(args, 0, ctx, MAX_PATH_BYTES, "path")?;
                        let full_path = sandboxed(data_dir_str, &path)?;
                        let size = std::fs::metadata(&full_path)
                            .map(|m| m.len())
                            .map_err(|e| {
                                JsNativeError::error()
                                    .with_message(format!("Failed to read file: {}", e))
                            })?;
                        if size > MAX_FILE_BYTES as u64 {
                            return Err(too_large("file", MAX_FILE_BYTES));
                        }
                        let content = std::fs::read_to_string(&full_path).map_err(|e| {
                            JsNativeError::error()
                                .with_message(format!("Failed to read file: {}", e))
                        })?;
                        Ok(JsValue::String(js_string!(content)))
                    },
                    (data_dir_str.clone(), can_read),
                ),
                js_string!("readFile"),
                1,
            )
            // storeData(key, value): key/value storage inside the data dir.
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, data_dir_str, ctx| {
                        check_deadline()?;
                        let key = arg_string(args, 0, ctx, MAX_STORAGE_KEY_BYTES, "storage key")?;
                        let value =
                            arg_string(args, 1, ctx, MAX_STORAGE_VALUE_BYTES, "storage value")?;

                        let storage_path = PathBuf::from(&data_dir_str).join(".storage.json");
                        let mut storage: HashMap<String, String> =
                            match std::fs::read_to_string(&storage_path) {
                                Ok(c) => serde_json::from_str(&c).unwrap_or_default(),
                                Err(_) => HashMap::new(),
                            };
                        storage.insert(key, value);

                        let body = serde_json::to_string_pretty(&storage)
                            .map_err(|e| JsNativeError::error().with_message(e.to_string()))?;
                        if body.len() > MAX_STORAGE_TOTAL_BYTES {
                            return Err(too_large("plugin storage", MAX_STORAGE_TOTAL_BYTES));
                        }
                        std::fs::write(&storage_path, body).map_err(|e| {
                            JsNativeError::error()
                                .with_message(format!("Failed to save storage: {}", e))
                        })?;
                        Ok(JsValue::Boolean(true))
                    },
                    data_dir_str.clone(),
                ),
                js_string!("storeData"),
                2,
            )
            // getData(key)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, data_dir_str, ctx| {
                        check_deadline()?;
                        let key = arg_string(args, 0, ctx, MAX_STORAGE_KEY_BYTES, "storage key")?;
                        let storage_path = PathBuf::from(&data_dir_str).join(".storage.json");
                        let storage: HashMap<String, String> =
                            match std::fs::read_to_string(&storage_path) {
                                Ok(c) => serde_json::from_str(&c).unwrap_or_default(),
                                Err(_) => HashMap::new(),
                            };
                        match storage.get(&key) {
                            Some(v) => Ok(JsValue::String(js_string!(v.clone()))),
                            None => Ok(JsValue::null()),
                        }
                    },
                    data_dir_str.clone(),
                ),
                js_string!("getData"),
                1,
            )
            // getConfig()
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, _args, config_str, _ctx| {
                        check_deadline()?;
                        match config_str {
                            Some(ref c) => Ok(JsValue::String(js_string!(c.clone()))),
                            None => Ok(JsValue::null()),
                        }
                    },
                    config_str.clone(),
                ),
                js_string!("getConfig"),
                0,
            )
            // createTab(configJson)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, (plugin_id, has_perm), ctx| {
                        require_permission(*has_perm, "CreateTab")?;

                        let raw = arg_string(args, 0, ctx, MAX_SMALL_ARG_BYTES, "tab config")?;
                        let title = serde_json::from_str::<JsonValue>(&raw)
                            .ok()
                            .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(String::from))
                            .unwrap_or_else(|| plugin_id.clone());
                        push_call(HostCall::OpenTab {
                            title: clamp(title, 120),
                        });
                        Ok(JsValue::Boolean(true))
                    },
                    (plugin_id.clone(), can_create_tab),
                ),
                js_string!("createTab"),
                1,
            )
            // clipboardRead()
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, _args, has_perm, _ctx| {
                        require_permission(*has_perm, "AccessClipboard")?;

                        match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                            Ok(text) if text.len() > MAX_CLIPBOARD_BYTES => {
                                Err(too_large("clipboard text", MAX_CLIPBOARD_BYTES))
                            }
                            Ok(text) => Ok(JsValue::String(js_string!(text))),
                            Err(e) => Err(JsNativeError::error()
                                .with_message(format!("Clipboard read failed: {}", e))
                                .into()),
                        }
                    },
                    can_clipboard,
                ),
                js_string!("clipboardRead"),
                0,
            )
            // clipboardWrite(content)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, has_perm, ctx| {
                        require_permission(*has_perm, "AccessClipboard")?;

                        let content =
                            arg_string(args, 0, ctx, MAX_CLIPBOARD_BYTES, "clipboard text")?;
                        match arboard::Clipboard::new().and_then(|mut c| c.set_text(content)) {
                            Ok(()) => Ok(JsValue::Boolean(true)),
                            Err(e) => Err(JsNativeError::error()
                                .with_message(format!("Clipboard write failed: {}", e))
                                .into()),
                        }
                    },
                    can_clipboard,
                ),
                js_string!("clipboardWrite"),
                1,
            )
            // sendToPlugin(targetId, messageJson)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, has_perm, ctx| {
                        require_permission(*has_perm, "AccessOtherPlugins")?;

                        let to = arg_string(args, 0, ctx, MAX_SMALL_ARG_BYTES, "plugin id")?;
                        let body = arg_string(args, 1, ctx, MAX_RESULT_BYTES, "message")?;
                        push_call(HostCall::Message {
                            to: clamp(to, 128),
                            body: clamp(body, 64 * 1024),
                        });
                        Ok(JsValue::Boolean(true))
                    },
                    can_other_plugins,
                ),
                js_string!("sendToPlugin"),
                2,
            )
            // httpRequest(url, method, body)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    move |_this, args, has_perm, ctx| {
                        require_permission(*has_perm, "NetworkAccess")?;

                        let url = arg_string(args, 0, ctx, MAX_URL_BYTES, "URL")?;
                        let method = arg_string(args, 1, ctx, MAX_SMALL_ARG_BYTES, "method")?;
                        let body = if args.get_or_undefined(2).is_null_or_undefined() {
                            None
                        } else {
                            Some(arg_string(
                                args,
                                2,
                                ctx,
                                MAX_HTTP_REQUEST_BYTES,
                                "request body",
                            )?)
                        };

                        // The request may not outlive the call it belongs to.
                        let budget = time_left().unwrap_or(MAX_CALL_DURATION);
                        match http_fetch(
                            &url,
                            &method,
                            body,
                            budget,
                            MAX_HTTP_RESPONSE_BYTES,
                            &is_blocked_addr,
                        ) {
                            Ok(reply) => {
                                let result = serde_json::json!({
                                    "status": reply.status,
                                    "headers": {},
                                    "body": reply.body,
                                });
                                Ok(JsValue::String(js_string!(result.to_string())))
                            }
                            Err(e) => Err(JsNativeError::error()
                                .with_message(format!("HTTP request failed: {}", e))
                                .into()),
                        }
                    },
                    can_network,
                ),
                js_string!("httpRequest"),
                3,
            )
            .build();

        self.context
            .register_global_property(
                js_string!("__dbhive_internal__"),
                internal,
                boa_engine::property::Attribute::all(),
            )
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let api_code = include_str!("js/dbhive_api.js");
        self.context
            .eval(Source::from_bytes(api_code))
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        Ok(())
    }

    /// Evaluate the plugin's source and capture its exports.
    pub fn execute(&mut self, code: &str) -> PluginResult<JsonValue> {
        arm_deadline(self.call_budget);
        // The plugin body runs inside an IIFE because Boa's eval scopes do
        // not persist assignments to globalThis.
        let wrapped = format!(
            "(function() {{\n  var __plugin_exports__ = {{}};\n{code}\n  return __plugin_exports__;\n}})()",
            code = code
        );

        let exports = self
            .context
            .eval(Source::from_bytes(&wrapped))
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        self.context
            .register_global_property(
                js_string!("__plugin_exports__"),
                exports,
                boa_engine::property::Attribute::all(),
            )
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        match self.stringify("__plugin_exports__") {
            Ok(Some(raw)) => Ok(serde_json::from_str(&raw).unwrap_or(JsonValue::Null)),
            _ => Ok(JsonValue::Null),
        }
    }

    /// Does the plugin export this function?
    pub fn exports(&mut self, function: &str) -> PluginResult<bool> {
        let function = checked_name(function)?;
        let src = format!(
            "typeof __plugin_exports__ !== 'undefined' && typeof __plugin_exports__.{} === 'function'",
            function
        );
        match self.context.eval(Source::from_bytes(&src)) {
            Ok(v) => Ok(v.as_boolean() == Some(true)),
            Err(e) => Err(PluginError::ExecutionError(e.to_string())),
        }
    }

    /// Call an exported function with one JSON argument, returning its result
    /// as raw JSON text.
    ///
    /// The argument is handed over as a global string and parsed by
    /// `JSON.parse` inside the runtime rather than interpolated into the
    /// source: JSON text is not JavaScript text (U+2028 and U+2029 are line
    /// terminators in JS but legal inside a JSON string), so interpolation
    /// could change the meaning of the program.
    pub fn call_raw(&mut self, function: &str, argument: &JsonValue) -> PluginResult<String> {
        let function = checked_name(function)?;
        arm_deadline(self.call_budget);

        if !self.exports(&function)? {
            return Err(PluginError::ExecutionError(format!(
                "Function '{}' not found in plugin exports",
                function
            )));
        }

        let arg_json = serde_json::to_string(argument)?;
        self.context
            .register_global_property(
                js_string!("__dbhive_arg_json__"),
                JsValue::String(js_string!(arg_json)),
                boa_engine::property::Attribute::all(),
            )
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let src = format!(
            "(function() {{\n\
               var __arg__ = JSON.parse(__dbhive_arg_json__);\n\
               var __result__ = __plugin_exports__.{}(__arg__);\n\
               return JSON.stringify(__result__ === undefined ? null : __result__);\n\
             }})()",
            function
        );

        let value = self
            .context
            .eval(Source::from_bytes(&src))
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let raw = value
            .as_string()
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_else(|| "null".to_string());

        if raw.len() > MAX_RESULT_BYTES {
            return Err(PluginError::ExecutionError(format!(
                "plugin returned {} bytes, limit is {}",
                raw.len(),
                MAX_RESULT_BYTES
            )));
        }
        Ok(raw)
    }

    /// Call an exported function and parse its result.
    pub fn call(&mut self, function: &str, argument: &JsonValue) -> PluginResult<JsonValue> {
        let raw = self.call_raw(function, argument)?;
        Ok(serde_json::from_str(&raw).unwrap_or(JsonValue::String(raw)))
    }

    /// Ask the plugin to describe its interface.
    pub fn render_ui(&mut self) -> PluginResult<PluginUi> {
        let raw = self.call_raw(ui::RENDER_HANDLER, &JsonValue::Null)?;
        PluginUi::parse(&raw).map_err(|e| PluginError::ExecutionError(e.to_string()))
    }

    /// Deliver a resolved UI event. The descriptor it may return replaces the
    /// current one; `None` means "unchanged".
    pub fn dispatch(&mut self, dispatch: &ui::Dispatch) -> PluginResult<Option<PluginUi>> {
        let raw = self.call_raw(&dispatch.function, &dispatch.argument)?;
        if raw == "null" {
            return Ok(None);
        }
        match PluginUi::parse(&raw) {
            Ok(descriptor) if !descriptor.is_empty() => Ok(Some(descriptor)),
            // A handler that returns a result rather than an interface is
            // normal; the interface then arrives through setUi, or not at all.
            _ => Ok(None),
        }
    }

    /// `onLoad` lifecycle hook. Absent is fine.
    pub fn call_on_load(&mut self) -> PluginResult<JsonValue> {
        self.call_optional("onLoad")
    }

    /// `onUnload` lifecycle hook. Absent is fine.
    pub fn call_on_unload(&mut self) -> PluginResult<JsonValue> {
        self.call_optional("onUnload")
    }

    fn call_optional(&mut self, function: &str) -> PluginResult<JsonValue> {
        if !self.exports(function)? {
            return Ok(serde_json::json!({
                "success": true,
                "message": format!("No {} hook defined", function)
            }));
        }
        self.call(function, &JsonValue::Null)
    }

    fn stringify(&mut self, expression: &str) -> PluginResult<Option<String>> {
        let src = format!("JSON.stringify({})", expression);
        match self.context.eval(Source::from_bytes(&src)) {
            Ok(v) => Ok(v.as_string().map(|s| s.to_std_string_escaped())),
            Err(e) => Err(PluginError::ExecutionError(e.to_string())),
        }
    }
}

/// Reject anything that is not a plain identifier before it is used to build
/// a call expression.
fn checked_name(function: &str) -> PluginResult<String> {
    if ui::is_safe_handler_name(function) {
        Ok(function.to_string())
    } else {
        Err(PluginError::ExecutionError(format!(
            "'{}' is not a valid function name",
            function
        )))
    }
}

fn sandboxed(data_dir: &str, path: &str) -> boa_engine::JsResult<PathBuf> {
    if !super::manifest::is_safe_relative_path(path) {
        return Err(JsNativeError::error()
            .with_message("Invalid path: directory traversal not allowed")
            .into());
    }
    Ok(PathBuf::from(data_dir).join(path))
}

fn too_large(what: &str, max_bytes: usize) -> boa_engine::JsError {
    JsNativeError::error()
        .with_message(format!("{} is larger than {} bytes", what, max_bytes))
        .into()
}

/// One string argument of a host API call, refused when it is longer than
/// `max_bytes`, so a plugin cannot make the host copy, store or send an
/// arbitrarily large value.
fn arg_string(
    args: &[JsValue],
    index: usize,
    ctx: &mut Context,
    max_bytes: usize,
    what: &str,
) -> boa_engine::JsResult<String> {
    let value = args.get_or_undefined(index).to_string(ctx)?;
    // UTF-16 units never outnumber UTF-8 bytes, so this rejects the worst
    // offenders before anything is converted.
    if value.len() > max_bytes {
        return Err(too_large(what, max_bytes));
    }
    let text = value.to_std_string_escaped();
    if text.len() > max_bytes {
        return Err(too_large(what, max_bytes));
    }
    Ok(text)
}

fn join_args(args: &[JsValue], ctx: &mut Context) -> String {
    let joined = args
        .iter()
        .map(|v| {
            v.to_string(ctx)
                .map(|s| {
                    // Clamp before converting: the string may be huge.
                    let units = s.len().min(MAX_CONSOLE_CHARS);
                    String::from_utf16_lossy(&s.to_vec()[..units])
                })
                .unwrap_or_else(|_| "undefined".to_string())
        })
        .collect::<Vec<_>>()
        .join(" ");
    clamp(joined, MAX_CONSOLE_CHARS)
}

fn clamp(mut s: String, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        s = s.chars().take(max_chars).collect();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::super::manifest::{PluginManifest, PluginStats};
    use super::*;

    // The JavaScript these tests run is written here, in the test. Nothing
    // reads a plugin, a manifest or a script off disk: a test that executes
    // whatever happens to be installed on the machine is not a test.

    const MANIFEST: &str = r#"{
      "id": "com.test.p", "name": "P", "version": "1.0.0",
      "author": { "name": "t" }, "category": "tool", "main": "index.js",
      "pluginType": "javascript",
      "permissions": ["modifyUI", "showNotification"],
      "minVersion": "0.1.0", "license": "MIT"
    }"#;

    /// A temporary data directory that cleans up after itself.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "dbhive-runtime-test-{}-{}",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn plugin(permissions: &[PluginPermission], dir: &std::path::Path) -> Plugin {
        let mut manifest = PluginManifest::parse(MANIFEST).unwrap();
        manifest.permissions = permissions.to_vec();
        Plugin {
            manifest,
            path: dir.to_path_buf(),
            enabled: true,
            loaded: false,
            config: Some(serde_json::json!({ "delimiter": ";" })),
            stats: PluginStats::new("2026-01-01T00:00:00Z".into()),
        }
    }

    fn runtime(
        permissions: &[PluginPermission],
        scratch: &Scratch,
        code: &str,
    ) -> PluginRuntimeSync {
        let p = plugin(permissions, &scratch.0);
        let mut rt = PluginRuntimeSync::new(&p, scratch.0.join("data")).unwrap();
        rt.initialize().unwrap();
        rt.execute(code).unwrap();
        rt
    }

    const UI_PLUGIN: &str = r#"
      __plugin_exports__ = {
        onLoad: function () { return { success: true }; },
        renderUi: function () {
          return {
            title: 'Test',
            toolbar: [ DBHive.ui.toolbarItem('tb', 'Go', { icon: 'export' }) ],
            panels: [ DBHive.ui.panel('Options', [
              DBHive.ui.input('name', 'Name', 'out.csv'),
              DBHive.ui.checkbox('flag', 'Flag', true),
              DBHive.ui.button('run', 'Run', { style: 'primary' }),
              DBHive.ui.button('custom', 'Custom', { action: 'doThing' })
            ]) ]
          };
        },
        onUiEvent: function (event) {
          DBHive.showNotification({ title: 'got', message: event.type + ':' + event.id });
          return { panels: [ DBHive.ui.panel('After', [
            DBHive.ui.text('pressed ' + event.id + ' with ' + event.fields.name, 'muted')
          ]) ] };
        },
        doThing: function () {
          DBHive.setUi({ panels: [ DBHive.ui.panel('Custom', [
            DBHive.ui.text('custom handler ran')
          ]) ] });
          return null;
        },
        readConfig: function () { return DBHive.getConfig(); }
      };
    "#;

    #[test]
    fn a_plugin_describes_an_interface_and_receives_its_events() {
        let scratch = Scratch::new("render");
        let mut rt = runtime(
            &[
                PluginPermission::ModifyUi,
                PluginPermission::ShowNotification,
            ],
            &scratch,
            UI_PLUGIN,
        );

        assert_eq!(rt.call_on_load().unwrap()["success"], true);

        let descriptor = rt.render_ui().unwrap();
        assert_eq!(descriptor.title.as_deref(), Some("Test"));
        assert_eq!(descriptor.toolbar.len(), 1);

        let fields = descriptor.initial_fields();
        assert_eq!(fields["name"], ui::FieldValue::Text("out.csv".into()));
        assert_eq!(fields["flag"], ui::FieldValue::Bool(true));

        // A press goes to the default handler, carrying the whole form, and
        // the descriptor the handler returns replaces the interface.
        let event = ui::UiEvent::ButtonPressed {
            id: "run".into(),
            fields: fields.clone(),
        };
        let call = ui::dispatch_for(&descriptor, &event).unwrap();
        assert_eq!(call.function, ui::DEFAULT_HANDLER);
        let next = rt
            .dispatch(&call)
            .unwrap()
            .expect("a replacement interface");
        match &next.panels[0].items[0] {
            ui::Item::Text { text, .. } => assert_eq!(text, "pressed run with out.csv"),
            other => panic!("expected text, got {:?}", other),
        }
        match rt.take_outbox().as_slice() {
            [HostCall::Notify(n)] => assert_eq!(n.message, "buttonPressed:run"),
            other => panic!("expected one notification, got {:?}", other),
        }

        // A button may nominate its own handler, and push an interface
        // instead of returning one.
        let event = ui::UiEvent::ButtonPressed {
            id: "custom".into(),
            fields,
        };
        let call = ui::dispatch_for(&descriptor, &event).unwrap();
        assert_eq!(call.function, "doThing");
        assert!(rt.dispatch(&call).unwrap().is_none());
        match rt.take_outbox().as_slice() {
            [HostCall::SetUi(pushed)] => assert_eq!(pushed.panels[0].title, "Custom"),
            other => panic!("expected one setUi, got {:?}", other),
        }
    }

    #[test]
    fn configuration_reaches_the_plugin() {
        let scratch = Scratch::new("config");
        let mut rt = runtime(&[PluginPermission::ModifyUi], &scratch, UI_PLUGIN);
        assert_eq!(
            rt.call("readConfig", &JsonValue::Null).unwrap(),
            serde_json::json!({ "delimiter": ";" })
        );
    }

    #[test]
    fn undeclared_permissions_are_refused_and_nothing_reaches_the_host() {
        let scratch = Scratch::new("permissions");
        let mut rt = runtime(
            &[], // an empty manifest permission list
            &scratch,
            "__plugin_exports__ = {
               renderUi:  function () { DBHive.setUi({}); return {}; },
               writeIt:   function () { return DBHive.writeFile('a.txt', 'x'); },
               readIt:    function () { return DBHive.readFile('a.txt'); },
               net:       function () { return DBHive.httpRequest({ url: 'https://example.com/' }); },
               notify:    function () { return DBHive.showNotification({ title: 't' }); } };",
        );

        assert!(rt.render_ui().is_err(), "setUi needs modifyUI");
        for f in ["writeIt", "readIt", "net", "notify"] {
            assert!(
                rt.call(f, &JsonValue::Null).is_err(),
                "{} should be denied",
                f
            );
        }
        assert!(rt.take_outbox().is_empty());
    }

    #[test]
    fn a_plugin_cannot_reach_the_database() {
        let scratch = Scratch::new("nodb");
        let mut rt = runtime(
            &[
                PluginPermission::ExecuteQuery,
                PluginPermission::ReadMetadata,
            ],
            &scratch,
            "__plugin_exports__ = {
               q: function () { return DBHive.executeQuery('SELECT 1', 'c'); },
               m: function () { return DBHive.getMetadata('c'); } };",
        );
        // Declaring the permission is not enough: there is no such capability.
        assert!(rt.call("q", &JsonValue::Null).is_err());
        assert!(rt.call("m", &JsonValue::Null).is_err());
    }

    #[test]
    fn files_outside_the_data_directory_are_unreachable() {
        let scratch = Scratch::new("files");
        let mut rt = runtime(
            &[PluginPermission::ReadFiles, PluginPermission::WriteFiles],
            &scratch,
            "__plugin_exports__ = {
               escape:  function () { return DBHive.readFile('../../../../etc/passwd'); },
               absolute: function () { return DBHive.writeFile('/tmp/dbhive-escape', 'x'); },
               own:     function () { DBHive.writeFile('mine.txt', 'ok'); return DBHive.readFile('mine.txt'); } };",
        );
        assert!(rt.call("escape", &JsonValue::Null).is_err());
        assert!(rt.call("absolute", &JsonValue::Null).is_err());
        assert_eq!(
            rt.call("own", &JsonValue::Null).unwrap(),
            JsonValue::String("ok".into())
        );
        assert!(!std::path::Path::new("/tmp/dbhive-escape").exists());
    }

    #[test]
    fn a_hostile_descriptor_is_refused_at_the_boundary() {
        let scratch = Scratch::new("hostile");
        let mut rt = runtime(
            &[PluginPermission::ModifyUi],
            &scratch,
            "__plugin_exports__ = { renderUi: function () {
               var items = [];
               for (var i = 0; i < 400; i++) {
                 items.push({ type: 'button', id: 'b' + i, label: 'x' });
               }
               return { panels: [{ title: 'too many', items: items }] };
             } };",
        );
        // 400 items in one panel is over the limit; the host does not draw it.
        assert!(rt.render_ui().is_err());
    }

    #[test]
    fn a_disabled_plugin_gets_no_runtime_at_all() {
        let scratch = Scratch::new("disabled");
        let mut p = plugin(&[], &scratch.0);
        p.enabled = false;
        assert!(PluginRuntimeSync::new(&p, scratch.0.join("data")).is_err());
    }

    #[test]
    fn an_endless_loop_ends_instead_of_pinning_the_thread() {
        // Deliberately slow (a few seconds): it runs the interpreter into its
        // iteration limit. Without the limit this test would never return,
        // which is exactly the failure it exists to prevent.
        let scratch = Scratch::new("loop");
        let mut rt = runtime(
            &[],
            &scratch,
            "__plugin_exports__ = { spin: function () { while (true) {} } };",
        );
        assert!(rt.call("spin", &JsonValue::Null).is_err());
    }

    #[test]
    fn blocks_private_and_loopback_urls() {
        let blocked = [
            "http://localhost/x",
            "http://LOCALHOST:3000/",
            "http://app.localhost/",
            "http://127.0.0.1:8080/",
            "http://[::1]/",
            "http://0.0.0.0/",
            "http://10.0.0.5/",
            "http://172.16.0.1/",
            "http://172.31.255.255/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "ftp://example.com/",
        ];
        for url in blocked {
            assert!(
                validate_outbound_url(url).is_err(),
                "{} should be blocked",
                url
            );
        }
    }

    #[test]
    fn allows_public_addresses() {
        assert!(validate_outbound_url("https://1.1.1.1/").is_ok());
        assert!(validate_outbound_url("http://93.184.216.34/").is_ok());
        // 172.32.x.x is outside the 172.16.0.0/12 private range.
        assert!(validate_outbound_url("http://172.32.0.1/").is_ok());
    }

    #[test]
    fn blocks_shared_multicast_and_embedded_ipv4_addresses() {
        let blocked = [
            "http://100.64.0.1/",          // carrier-grade NAT, VPN meshes
            "http://0.1.2.3/",             // 0.0.0.0/8
            "http://224.0.0.1/",           // multicast
            "http://[::ffff:127.0.0.1]/",  // IPv4-mapped loopback
            "http://[::127.0.0.1]/",       // IPv4-compatible loopback
            "http://[64:ff9b::7f00:1]/",   // NAT64 of 127.0.0.1
            "http://[2002:c0a8:0101::1]/", // 6to4 of 192.168.1.1
            "http://[fec0::1]/",           // site-local
            "http://[ff02::1]/",           // multicast
        ];
        for url in blocked {
            assert!(
                validate_outbound_url(url).is_err(),
                "{} should be blocked",
                url
            );
        }
        assert!(validate_outbound_url("http://[2606:4700:4700::1111]/").is_ok());
        assert!(validate_outbound_url("http://100.128.0.1/").is_ok());
    }

    /// A loopback HTTP server that answers every connection with `response`
    /// and counts the connections it accepted.
    struct TestServer {
        addr: SocketAddr,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TestServer {
        fn start(response: Vec<u8>) -> Self {
            use std::io::Write;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = std::sync::Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            // Detached: the thread ends with the test process.
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Read the request head before answering.
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                }
            });
            TestServer { addr, hits }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.addr, path)
        }

        fn hits(&self) -> usize {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn fetch_allowing(
        allowed: SocketAddr,
        url: &str,
        max_bytes: usize,
    ) -> Result<HttpReply, String> {
        // The production rule, with one hole for the test server itself:
        // without it no local server could be reached at all.
        let guard = move |addr: &SocketAddr| *addr != allowed && is_blocked_addr(addr);
        http_fetch(url, "GET", None, Duration::from_secs(10), max_bytes, &guard)
    }

    #[test]
    fn a_redirect_to_loopback_is_refused_and_never_requested() {
        let internal = TestServer::start(
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret".to_vec(),
        );
        let public = TestServer::start(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                internal.url("/admin")
            )
            .into_bytes(),
        );

        let error = fetch_allowing(public.addr, &public.url("/"), 1024).unwrap_err();
        assert!(error.contains("blocked address 127.0.0.1"), "{error}");
        assert_eq!(public.hits(), 1, "the first hop is made");
        assert_eq!(internal.hits(), 0, "the redirect target is never contacted");
    }

    #[test]
    fn an_allowed_redirect_is_followed_and_a_loop_of_them_ends() {
        let target = TestServer::start(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
        );
        let hop = TestServer::start(
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                target.url("/done")
            )
            .into_bytes(),
        );
        let (a, b) = (hop.addr, target.addr);
        let guard = move |addr: &SocketAddr| *addr != a && *addr != b && is_blocked_addr(addr);
        let reply = http_fetch(
            &hop.url("/"),
            "GET",
            None,
            Duration::from_secs(10),
            1024,
            &guard,
        )
        .unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (200, "ok"));

        // A server that redirects to itself for ever.
        let spinner = TestServer::start(
            b"HTTP/1.1 302 Found\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let error = fetch_allowing(spinner.addr, &spinner.url("/"), 1024).unwrap_err();
        assert!(error.contains("redirects"), "{error}");
        assert_eq!(spinner.hits(), MAX_REDIRECTS + 1);
    }

    #[test]
    fn an_oversized_response_body_is_refused() {
        // Declared up front: refused from the header alone.
        let mut declared =
            b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n".to_vec();
        declared.extend(vec![b'a'; 4096]);
        let server = TestServer::start(declared);
        let error = fetch_allowing(server.addr, &server.url("/"), 1024).unwrap_err();
        assert!(error.contains("larger than 1024 bytes"), "{error}");

        // No length given: the read itself stops at the cap.
        let mut streamed = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        streamed.extend(vec![b'a'; 4096]);
        let server = TestServer::start(streamed);
        let error = fetch_allowing(server.addr, &server.url("/"), 1024).unwrap_err();
        assert!(error.contains("larger than 1024 bytes"), "{error}");

        // A body at the cap is fine.
        let mut exact =
            b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n".to_vec();
        exact.extend(vec![b'a'; 1024]);
        let server = TestServer::start(exact);
        let reply = fetch_allowing(server.addr, &server.url("/"), 1024).unwrap();
        assert_eq!(reply.body.len(), 1024);
    }

    #[test]
    fn a_plugin_cannot_reach_loopback_through_the_api() {
        let server = TestServer::start(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
        );
        let scratch = Scratch::new("ssrf");
        let code = format!(
            "__plugin_exports__ = {{ go: function () {{
               return __dbhive_internal__.httpRequest('{}', 'GET', null); }} }};",
            server.url("/")
        );
        let mut rt = runtime(&[PluginPermission::NetworkAccess], &scratch, &code);
        let error = rt.call("go", &JsonValue::Null).unwrap_err().to_string();
        assert!(error.contains("blocked address"), "{error}");
        assert_eq!(server.hits(), 0);
    }

    #[test]
    fn oversized_values_are_refused_at_the_host_boundary() {
        let scratch = Scratch::new("sizes");
        let mut rt = runtime(
            &[
                PluginPermission::WriteFiles,
                PluginPermission::ReadFiles,
                PluginPermission::NetworkAccess,
            ],
            &scratch,
            "function big(n) { return 'a'.repeat(n); }
             __plugin_exports__ = {
               value:  function () { return __dbhive_internal__.storeData('k', big(262145)); },
               key:    function () { return __dbhive_internal__.storeData(big(257), 'v'); },
               file:   function () { return __dbhive_internal__.writeFile('f.txt', big(5242881)); },
               body:   function () { return __dbhive_internal__.httpRequest('https://1.1.1.1/', 'POST', big(1048577)); },
               url:    function () { return __dbhive_internal__.httpRequest('https://1.1.1.1/' + big(8193), 'GET', null); },
               buffer: function () { return new ArrayBuffer(33554433).byteLength; },
               fits:   function () { __dbhive_internal__.storeData('k', big(262144));
                                     return __dbhive_internal__.getData('k').length; } };",
        );
        for f in ["value", "key", "file", "body", "url"] {
            let error = rt.call(f, &JsonValue::Null).unwrap_err().to_string();
            assert!(error.contains("larger than"), "{f}: {error}");
        }
        assert!(rt.call("buffer", &JsonValue::Null).is_err());
        assert!(!scratch.0.join("data").join("f.txt").exists());
        assert_eq!(
            rt.call("fits", &JsonValue::Null).unwrap(),
            serde_json::json!(262144)
        );
    }

    #[test]
    fn the_key_value_store_has_a_total_size() {
        let scratch = Scratch::new("quota");
        let mut rt = runtime(
            &[],
            &scratch,
            "__plugin_exports__ = { fill: function () {
               var v = 'a'.repeat(262144);
               for (var i = 0; i < 40; i++) { __dbhive_internal__.storeData('k' + i, v); }
             } };",
        );
        let error = rt.call("fill", &JsonValue::Null).unwrap_err().to_string();
        assert!(error.contains("plugin storage is larger than"), "{error}");
        let stored = std::fs::metadata(scratch.0.join("data").join(".storage.json")).unwrap();
        assert!(stored.len() <= MAX_STORAGE_TOTAL_BYTES as u64);
    }

    #[test]
    fn host_calls_fail_once_the_time_budget_is_spent() {
        let scratch = Scratch::new("deadline");
        let mut rt = runtime(
            &[PluginPermission::WriteFiles],
            &scratch,
            "__plugin_exports__ = {
               store: function () { return __dbhive_internal__.storeData('k', 'v'); },
               write: function () { return __dbhive_internal__.writeFile('late.txt', 'x'); },
               pure:  function () { return 1 + 1; } };",
        );
        assert_eq!(
            rt.call("store", &JsonValue::Null).unwrap(),
            serde_json::json!(true)
        );

        rt.call_budget = Duration::ZERO;
        for f in ["store", "write"] {
            let error = rt.call(f, &JsonValue::Null).unwrap_err().to_string();
            assert!(error.contains("time limit"), "{f}: {error}");
        }
        assert!(!scratch.0.join("data").join("late.txt").exists());
        // Honest about the limit of the guard: JavaScript that never calls
        // the host is not interrupted by it.
        assert_eq!(
            rt.call("pure", &JsonValue::Null).unwrap(),
            serde_json::json!(2)
        );
    }

    #[test]
    fn runaway_recursion_ends_with_an_error() {
        let scratch = Scratch::new("recursion");
        let mut rt = runtime(
            &[],
            &scratch,
            "__plugin_exports__ = { dive: function () { function f() { return f(); } return f(); } };",
        );
        assert!(rt.call("dive", &JsonValue::Null).is_err());
    }

    #[test]
    fn function_names_are_checked_before_they_reach_eval() {
        assert!(checked_name("onUiEvent").is_ok());
        for evil in ["x();evil();//", "a.b", "", "1x", "a b"] {
            assert!(checked_name(evil).is_err(), "{:?}", evil);
        }
    }

    #[test]
    fn file_paths_stay_in_the_data_directory() {
        assert!(sandboxed("/data/p", "out.csv").is_ok());
        for bad in ["../escape", "/etc/passwd", "a/../../b"] {
            assert!(sandboxed("/data/p", bad).is_err(), "{}", bad);
        }
    }
}
