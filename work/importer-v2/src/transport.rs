//! Blocking Steam CEF transport.
//!
//! Mirrors `transport.go`: discover the SharedJSContext target over the local
//! DevTools HTTP endpoint, verify the loopback websocket URL, then evaluate the
//! embedded bridge source through `Runtime.evaluate`.

use std::io::Read;
use std::net::TcpStream;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::shared::BRIDGE_SOURCE;

pub trait Evaluator: Send + Sync {
    fn eval(&self, arg: Value) -> Result<Value, String>;
    fn close(&self);
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Deserialize)]
struct Target {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
}

struct CdpInner {
    ws: Option<Ws>,
    seq: u64,
}

pub struct CdpClient {
    inner: Mutex<CdpInner>,
}

impl CdpClient {
    fn lock(&self) -> MutexGuard<'_, CdpInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn abort(inner: &mut CdpInner) {
        if let Some(mut ws) = inner.ws.take() {
            let _ = ws.close(None);
            let _ = ws.flush();
        }
    }

    pub fn close(&self) {
        let mut inner = self.lock();
        Self::abort(&mut inner);
    }
}

impl Evaluator for CdpClient {
    fn eval(&self, arg: Value) -> Result<Value, String> {
        let mut inner = self.lock();
        inner.seq += 1;
        let seq = inner.seq;
        let arg_json = serde_json::to_string(&arg).map_err(|e| e.to_string())?;

        // Build the expression by concatenation rather than `format!`, so the
        // bridge source and JSON argument are inserted verbatim.
        let mut expression = String::with_capacity(BRIDGE_SOURCE.len() + arg_json.len() + 200);
        expression.push_str("(async()=>{try{return {ok:true,value:await (");
        expression.push_str(BRIDGE_SOURCE);
        expression.push_str(")(");
        expression.push_str(&arg_json);
        expression.push_str(")};}catch(e){return {ok:false,error:String(e&&e.message||e)};}})()");

        let request = json!({
            "id": seq,
            "method": "Runtime.evaluate",
            "params": {
                "expression": expression,
                "awaitPromise": true,
                "returnByValue": true,
                "allowUnsafeEvalBlockedByCSP": true,
            },
        });
        let text = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        let Some(ws) = inner.ws.as_mut() else {
            return Err("连接已关闭".to_string());
        };
        if let Err(e) = ws.send(Message::text(text)) {
            Self::abort(&mut inner);
            return Err(e.to_string());
        }

        loop {
            let read = match inner.ws.as_mut() {
                Some(ws) => ws.read(),
                None => return Err("连接已关闭".to_string()),
            };
            let message = match read {
                Ok(message) => message,
                Err(e) => {
                    Self::abort(&mut inner);
                    return Err(interrupted(&e));
                }
            };
            let text = match message {
                Message::Text(t) => t.as_str().to_string(),
                Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                Message::Close(_) => {
                    Self::abort(&mut inner);
                    return Err(interrupted("connection closed"));
                }
                _ => continue,
            };
            let reply: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    Self::abort(&mut inner);
                    return Err(format!("Steam 调试接口返回无效 JSON：{e}"));
                }
            };
            if reply.get("id").and_then(Value::as_u64) != Some(seq) {
                continue;
            }

            let err_text = reply
                .get("error")
                .filter(|v| !v.is_null())
                .map(Value::to_string)
                .unwrap_or_default();
            let exception = reply
                .pointer("/result/exceptionDetails")
                .filter(|v| !v.is_null())
                .map(Value::to_string)
                .unwrap_or_default();
            if !err_text.is_empty() || !exception.is_empty() {
                return Err(format!("Steam 调试接口返回异常：{err_text} {exception}"));
            }

            let value = reply
                .pointer("/result/result/value")
                .cloned()
                .unwrap_or(Value::Null);
            let ok = value
                .get("ok")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !ok {
                let message = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return Err(format!("Steam：{message}"));
            }
            return Ok(value.get("value").cloned().unwrap_or(Value::Null));
        }
    }

    fn close(&self) {
        CdpClient::close(self);
    }
}

fn interrupted(error: impl std::fmt::Display) -> String {
    format!(
        "连接中断或操作超时。停止后续操作，重启 Steam 后重新预览；不要盲目重试：{error}"
    )
}

fn loopback_host(url: &url::Url) -> bool {
    match url.host_str() {
        Some(host) => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1"
        }
        None => false,
    }
}

fn steam_target(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some("steamloopback.host")
        && (url.path().starts_with("/routes/") || url.path() == "/index.html")
}

pub fn connect(port: u16) -> Result<CdpClient, String> {
    let port = crate::shared::normalize_cdp_port(port);

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(4))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get(format!("http://127.0.0.1:{port}/json"))
        .send()
        .map_err(|e| format!("无法连接 Steam，请先用菜单 1 启动连接模式：{e}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("连接端口不是可用的 Steam 调试端点 (HTTP {status})"));
    }

    let mut body = Vec::new();
    response
        .take(4 << 20)
        .read_to_end(&mut body)
        .map_err(|e| e.to_string())?;
    let targets: Vec<Target> = serde_json::from_slice(&body).map_err(|e| e.to_string())?;

    for title in [
        "SharedJSContext",
        "Steam Shared Context presented by Valve™",
        "Steam",
        "SP",
    ] {
        for target in &targets {
            if target.title != title {
                continue;
            }
            let Ok(page_url) = url::Url::parse(&target.url) else {
                continue;
            };
            if !steam_target(&page_url) {
                continue;
            }
            let Ok(ws_url) = url::Url::parse(&target.web_socket_debugger_url) else {
                continue;
            };
            if ws_url.scheme() != "ws" || !loopback_host(&ws_url) || ws_url.port() != Some(port) {
                continue;
            }

            let (mut ws, _) = tungstenite::connect(target.web_socket_debugger_url.as_str())
                .map_err(|e| e.to_string())?;
            ws.set_config(|config| {
                config.max_message_size = Some(64 << 20);
                config.max_frame_size = Some(64 << 20);
            });
            if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_read_timeout(Some(Duration::from_secs(45)));
            }
            return Ok(CdpClient {
                inner: Mutex::new(CdpInner {
                    ws: Some(ws),
                    seq: 0,
                }),
            });
        }
    }

    Err("Steam 的库上下文未就绪。请打开库，等待载入后重试；不要同时运行其他收藏管理器".to_string())
}
