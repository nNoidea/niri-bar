use crate::niri::model::{Event, OutputInfo, WindowInfo, WorkspaceInfo};
use serde_json::json;
use std::collections::HashMap;
use std::env;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const MAX_IPC_LINE: u64 = 8 * 1024 * 1024;
const IPC_TIMEOUT: Duration = Duration::from_millis(1000);

/// Niri socket path from `$NIRI_SOCKET` (set by Niri for its clients).
pub fn get_socket_path() -> Option<String> {
    env::var("NIRI_SOCKET").ok()
}

#[derive(serde::Deserialize)]
enum NiriResponse<R> {
    Ok(R),
    Err(String),
}

/// Encode an action payload as a newline-terminated Niri request.
pub fn build_action_request(action_payload: serde_json::Value) -> String {
    let req = json!({ "Action": action_payload });
    format!("{req}\n")
}

/// Describe a JSON parse failure without echoing payload contents, which may hold
/// window titles. `serde_json` quotes offending values in its own message, so that
/// text is kept only in forms that carry field and type names.
fn describe_json_error(e: &serde_json::Error, line: &str) -> String {
    let msg = e.to_string();
    let only_names = (msg.starts_with("missing field") || msg.starts_with("invalid type")) && !msg.contains('"');
    let reason = if only_names {
        msg
    } else {
        format!("{:?} error at line {} column {}", e.classify(), e.line(), e.column())
    };
    format!("{reason} ({} bytes)", line.len())
}

/// Parse a `{"Ok": …}` / `{"Err": …}` Niri response line.
/// Parse errors never include payload contents (see [`describe_json_error`]).
pub fn parse_niri_response<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, String> {
    match serde_json::from_str::<NiriResponse<T>>(line.trim()) {
        Ok(NiriResponse::Ok(val)) => Ok(val),
        Ok(NiriResponse::Err(err)) => Err(format!("Niri error: {err}")),
        Err(e) => Err(format!("Failed to parse response: {}", describe_json_error(&e, line))),
    }
}

async fn write_and_read_line<R: tokio::io::AsyncBufRead + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    req_bytes: &[u8],
    line: &mut String,
    label: &str,
) -> Result<(), String> {
    writer
        .write_all(req_bytes)
        .await
        .map_err(|e| format!("Failed to send {label} to Niri socket: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("Failed to flush Niri socket: {e}"))?;
    line.clear();
    let n = reader
        .take(MAX_IPC_LINE)
        .read_line(line)
        .await
        .map_err(|e| format!("Failed to read {label} response from Niri socket: {e}"))?;
    if n == 0 {
        return Err(format!("Unexpected EOF reading {label} response from Niri socket"));
    }
    if line.len() >= MAX_IPC_LINE as usize && !line.ends_with('\n') {
        return Err(format!("{label} response exceeds 8MB cap"));
    }
    Ok(())
}

async fn connect_niri_socket(socket_path: &str) -> Result<tokio::net::UnixStream, String> {
    tokio::net::UnixStream::connect(socket_path)
        .await
        .map_err(|e| format!("Failed to connect to Niri socket at {socket_path}: {e}"))
}

pub(crate) async fn execute_actions_at(socket_path: &str, action_payloads: &[serde_json::Value]) -> Result<(), String> {
    tokio::time::timeout(IPC_TIMEOUT, async {
        let mut stream = connect_niri_socket(socket_path).await?;
        let (rd, mut wr) = stream.split();
        let mut reader = tokio::io::BufReader::new(rd);
        let mut line = String::new();

        for payload in action_payloads {
            let req_str = build_action_request(payload.clone());
            write_and_read_line(&mut reader, &mut wr, req_str.as_bytes(), &mut line, "action").await?;
            let _: serde_json::Value = parse_niri_response(&line)?;
        }
        Ok(())
    })
    .await
    .map_err(|_| "Timed out executing action on Niri socket".to_string())?
}

async fn execute_actions(action_payloads: &[serde_json::Value]) -> Result<(), String> {
    let socket_path = get_socket_path().ok_or_else(|| "NIRI_SOCKET environment variable not set".to_string())?;
    execute_actions_at(&socket_path, action_payloads).await
}

async fn execute_action(action_payload: serde_json::Value) -> Result<(), String> {
    execute_actions(&[action_payload]).await
}

pub async fn focus_window(id: u64) -> Result<(), String> {
    execute_action(json!({ "FocusWindow": { "id": id } })).await
}

pub async fn close_window(id: u64) -> Result<(), String> {
    execute_action(json!({ "CloseWindow": { "id": id } })).await
}

pub async fn move_window_to_column(id: u64, index: usize) -> Result<(), String> {
    // One connection for focus+move: halves timeout exposure and shrinks
    // the focus-change race window (server-side focus is still not atomic).
    execute_actions(&[
        json!({ "FocusWindow": { "id": id } }),
        json!({ "MoveColumnToIndex": { "index": index } }),
    ])
    .await
}

fn build_move_to_workspace_actions(id: u64, workspace_id: u64, index: usize) -> Vec<serde_json::Value> {
    vec![
        json!({ "FocusWindow": { "id": id } }),
        json!({ "MoveColumnToWorkspace": { "reference": { "Id": workspace_id }, "focus": true } }),
        json!({ "MoveColumnToIndex": { "index": index } }),
    ]
}

pub async fn move_window_to_workspace(id: u64, workspace_id: u64, index: usize) -> Result<(), String> {
    let actions = build_move_to_workspace_actions(id, workspace_id, index);
    execute_actions(&actions).await
}

fn build_move_to_monitor_actions(
    id: u64,
    output: &str,
    workspace_id: Option<u64>,
    target_slot: Option<usize>,
) -> Vec<serde_json::Value> {
    // One connection for focus+move(+workspace)(+index).
    let mut actions = vec![
        json!({ "FocusWindow": { "id": id } }),
        json!({ "MoveColumnToMonitor": { "output": output } }),
    ];
    if let Some(ws_id) = workspace_id {
        actions.push(json!({ "MoveColumnToWorkspace": { "reference": { "Id": ws_id }, "focus": true } }));
    }
    if let Some(slot) = target_slot {
        actions.push(json!({ "MoveColumnToIndex": { "index": slot } }));
    }
    actions
}

pub async fn move_window_to_monitor(
    id: u64,
    output: &str,
    workspace_id: Option<u64>,
    target_slot: Option<usize>,
) -> Result<(), String> {
    let actions = build_move_to_monitor_actions(id, output, workspace_id, target_slot);
    execute_actions(&actions).await
}

pub(crate) async fn fetch_niri_resource_at<T: serde::de::DeserializeOwned>(
    socket_path: &str,
    resource_name: &str,
) -> Result<T, String> {
    let line = tokio::time::timeout(IPC_TIMEOUT, async {
        let mut stream = connect_niri_socket(socket_path).await?;
        let (rd, mut wr) = stream.split();
        let mut reader = tokio::io::BufReader::new(rd);
        let mut line = String::new();
        let req = format!("\"{resource_name}\"\n");
        write_and_read_line(&mut reader, &mut wr, req.as_bytes(), &mut line, resource_name).await?;
        Ok::<String, String>(line)
    })
    .await
    .map_err(|_| format!("Timed out fetching {resource_name} from Niri socket"))??;

    parse_niri_response(&line)
}

async fn fetch_niri_resource<T: serde::de::DeserializeOwned>(resource_name: &str) -> Result<T, String> {
    let socket_path = get_socket_path().ok_or_else(|| "NIRI_SOCKET environment variable not set".to_string())?;
    fetch_niri_resource_at(&socket_path, resource_name).await
}

pub async fn fetch_outputs() -> Result<HashMap<String, OutputInfo>, String> {
    #[derive(serde::Deserialize)]
    struct OkPayload {
        #[serde(rename = "Outputs")]
        outputs: Option<HashMap<String, OutputInfo>>,
    }

    let payload: OkPayload = fetch_niri_resource("Outputs").await?;
    Ok(payload.outputs.unwrap_or_default())
}

pub async fn fetch_windows() -> Result<Vec<WindowInfo>, String> {
    #[derive(serde::Deserialize)]
    struct OkPayload {
        #[serde(rename = "Windows")]
        windows: Option<Vec<WindowInfo>>,
    }

    let payload: OkPayload = fetch_niri_resource("Windows").await?;
    Ok(payload.windows.unwrap_or_default())
}

pub async fn fetch_workspaces() -> Result<Vec<WorkspaceInfo>, String> {
    #[derive(serde::Deserialize)]
    struct OkPayload {
        #[serde(rename = "Workspaces")]
        workspaces: Option<Vec<WorkspaceInfo>>,
    }

    let payload: OkPayload = fetch_niri_resource("Workspaces").await?;
    Ok(payload.workspaces.unwrap_or_default())
}

pub async fn open_event_stream() -> Result<tokio::io::BufReader<tokio::net::UnixStream>, String> {
    let socket_path = get_socket_path().ok_or_else(|| "NIRI_SOCKET environment variable not set".to_string())?;
    let stream = tokio::time::timeout(IPC_TIMEOUT, async {
        let mut stream = connect_niri_socket(&socket_path).await?;

        stream
            .write_all(b"\"EventStream\"\n")
            .await
            .map_err(|e| format!("Failed to send EventStream request to Niri socket: {}", e))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("Failed to flush Niri socket stream: {}", e))?;
        Ok::<_, String>(stream)
    })
    .await
    .map_err(|_| "Timed out opening Niri event stream".to_string())??;

    Ok(tokio::io::BufReader::new(stream))
}

pub async fn read_event_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: u64,
) -> Result<Option<()>, String> {
    buf.clear();
    let n = reader
        .take(max_bytes)
        .read_line(buf)
        .await
        .map_err(|e| format!("Failed to read Niri event: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() >= max_bytes as usize && !buf.ends_with('\n') {
        return Err(format!("Niri event line exceeds {max_bytes}-byte cap"));
    }
    Ok(Some(()))
}

pub async fn read_event_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
) -> Result<Option<()>, String> {
    read_event_line_bounded(reader, buf, MAX_IPC_LINE).await
}

/// Name of an externally tagged event (`{"Name":…`), readable even if the rest is malformed.
fn event_name(line: &str) -> &str {
    line.strip_prefix("{\"")
        .and_then(|rest| rest.split_once('"'))
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("unknown")
}

fn parse_event(line: &str) -> Result<Event, String> {
    serde_json::from_str::<Event>(line).map_err(|e| {
        format!(
            "Failed to parse IPC event {}: {}",
            event_name(line),
            describe_json_error(&e, line)
        )
    })
}

pub fn parse_event_line(line_str: &str) -> Option<Event> {
    let trimmed = line_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    parse_event(trimmed).map_err(|e| log_warn!("niri", "{e}")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_action_request() {
        let focus_req = build_action_request(json!({ "FocusWindow": { "id": 42 } }));
        assert_eq!(focus_req, "{\"Action\":{\"FocusWindow\":{\"id\":42}}}\n");

        let move_req = build_action_request(json!({ "MoveColumnToMonitor": { "output": "eDP-1" } }));
        assert_eq!(
            move_req,
            "{\"Action\":{\"MoveColumnToMonitor\":{\"output\":\"eDP-1\"}}}\n"
        );
    }

    #[test]
    fn test_parse_niri_response_ok() {
        let line =
            "{\"Ok\": {\"Windows\": [{\"id\": 1, \"is_focused\": true, \"layout\": null, \"workspace_id\": 1}]}}\n";
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct WinList {
            #[serde(rename = "Windows")]
            windows: Vec<WindowInfo>,
        }
        let parsed: WinList = parse_niri_response(line).expect("Should parse Ok response");
        assert_eq!(parsed.windows.len(), 1);
        assert_eq!(parsed.windows[0].id, 1);
    }

    #[test]
    fn test_parse_niri_response_err() {
        let line = "{\"Err\": \"no window with id 99\"}";
        let parsed: Result<serde_json::Value, String> = parse_niri_response(line);
        assert!(parsed.is_err());
        assert!(parsed.unwrap_err().contains("no window with id 99"));
    }

    #[test]
    fn test_parse_niri_response_malformed() {
        let line = "invalid json payload";
        let parsed: Result<serde_json::Value, String> = parse_niri_response(line);
        assert!(parsed.is_err());
        assert!(parsed.unwrap_err().contains("Failed to parse response"));
    }

    #[test]
    fn test_parse_errors_never_expose_payload_contents() {
        #[derive(serde::Deserialize, Debug)]
        struct WinList {
            #[serde(rename = "Windows")]
            _windows: Vec<WindowInfo>,
        }
        // Each window list breaks the schema differently. serde_json quotes the
        // offending value in its own message, so that text must not leak either.
        let bad_windows = [
            r#"{"id":"SecretTitle","title":"SecretTitle"}"#,
            r#"{"title":"SecretTitle","is_focused":null}"#,
            r#"{"id":1,"title":"SecretTitle","layout":"SecretTitle"}"#,
            r#"{"id":1,"title":"SecretTitle"#,
        ];
        for win in bad_windows {
            let response = format!(r#"{{"Ok":{{"Windows":[{win}]}}}}"#);
            let err = parse_niri_response::<WinList>(&response).expect_err("malformed response must fail");
            assert!(err.contains("Failed to parse response"), "got: {err}");
            assert!(!err.contains("Secret"), "response error leaked payload: {err}");

            let event = format!(r#"{{"WindowsChanged":{{"windows":[{win}]}}}}"#);
            let err = parse_event(&event).expect_err("malformed event must fail");
            assert!(err.contains("WindowsChanged"), "must name the event, got: {err}");
            assert!(!err.contains("Secret"), "event error leaked payload: {err}");
        }
        // Errors that only name fields and types stay readable for diagnosis.
        let err = parse_event(r#"{"WindowClosed":{}}"#).expect_err("missing id must fail");
        assert!(err.contains("missing field `id`"), "got: {err}");
    }

    #[test]
    fn test_execute_actions_async_on_unix_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = crate::util::TestTempDir::new("ipc_exec");
        let sock_path = dir.join("niri.sock");

        crate::runtime::handle().block_on(async move {
            let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (rd, mut wr) = stream.into_split();
                let mut lines = BufReader::new(rd).lines();
                let mut received = Vec::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    received.push(line);
                    wr.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
                }
                received
            });

            execute_actions_at(
                &sock_path.to_string_lossy(),
                &[
                    json!({ "FocusWindow": { "id": 7 } }),
                    json!({ "MoveColumnToIndex": { "index": 3 } }),
                ],
            )
            .await
            .expect("Async execute_actions_at must succeed");

            let received = server.await.unwrap();
            assert_eq!(received.len(), 2);
            assert_eq!(received[0], "{\"Action\":{\"FocusWindow\":{\"id\":7}}}");
            assert_eq!(received[1], "{\"Action\":{\"MoveColumnToIndex\":{\"index\":3}}}");
        });
    }

    #[test]
    fn test_fetch_niri_resource_at_unix_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = crate::util::TestTempDir::new("ipc_fetch");
        let sock_path = dir.join("niri.sock");

        crate::runtime::handle().block_on(async move {
            let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (rd, mut wr) = stream.into_split();
                let mut lines = BufReader::new(rd).lines();
                let req = lines.next_line().await.unwrap().unwrap();
                wr.write_all(b"{\"Ok\":{\"Workspaces\":[{\"id\":9,\"idx\":1,\"output\":\"eDP-1\",\"is_active\":true,\"is_focused\":true}]}}\n")
                    .await
                    .unwrap();
                req
            });

            #[derive(serde::Deserialize)]
            struct Payload {
                #[serde(rename = "Workspaces")]
                workspaces: Vec<WorkspaceInfo>,
            }
            let fetched: Payload = fetch_niri_resource_at(&sock_path.to_string_lossy(), "Workspaces")
                .await
                .expect("fetch_niri_resource_at must succeed");
            assert_eq!(fetched.workspaces.len(), 1);
            assert_eq!(fetched.workspaces[0].id, 9);
            assert_eq!(server.await.unwrap(), "\"Workspaces\"");
        });
    }

    #[test]
    fn test_read_event_line_bounded_enforces_cap_and_eof() {
        crate::runtime::handle().block_on(async {
            let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(b"{\"Other\":{}}\n".to_vec()));
            let mut line = String::new();
            assert_eq!(
                read_event_line_bounded(&mut reader, &mut line, 1024).await,
                Ok(Some(()))
            );
            assert_eq!(line, "{\"Other\":{}}\n");
            assert_eq!(read_event_line_bounded(&mut reader, &mut line, 1024).await, Ok(None));

            let huge = format!("{}\n", "x".repeat(256));
            let mut huge_reader = tokio::io::BufReader::new(std::io::Cursor::new(huge.into_bytes()));
            let res = read_event_line_bounded(&mut huge_reader, &mut line, 64).await;
            assert!(res.is_err(), "Event line exceeding max_bytes cap must return Err");
        });
    }

    #[test]
    fn test_write_and_read_line_detects_eof() {
        crate::runtime::handle().block_on(async {
            let (client, mut server) = tokio::net::UnixStream::pair().unwrap();
            let server_task = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 32];
                let _ = server.read(&mut buf).await;
                let _ = server.shutdown().await;
            });
            let (rd, mut wr) = client.into_split();
            let mut reader = tokio::io::BufReader::new(rd);
            let mut line = String::new();
            let res = write_and_read_line(&mut reader, &mut wr, b"\"Outputs\"\n", &mut line, "Outputs").await;
            let _ = server_task.await;
            assert!(
                res.is_err() && res.unwrap_err().contains("EOF"),
                "EOF from Niri socket must return Err mentioning EOF"
            );
        });
    }

    #[test]
    fn test_move_window_to_workspace_and_monitor_payloads() {
        let ws_actions = build_move_to_workspace_actions(42, 10, 2);
        assert_eq!(
            ws_actions,
            vec![
                json!({ "FocusWindow": { "id": 42 } }),
                json!({ "MoveColumnToWorkspace": { "reference": { "Id": 10 }, "focus": true } }),
                json!({ "MoveColumnToIndex": { "index": 2 } }),
            ]
        );

        let mon_with_ws = build_move_to_monitor_actions(42, "DP-1", Some(30), Some(1));
        assert_eq!(
            mon_with_ws,
            vec![
                json!({ "FocusWindow": { "id": 42 } }),
                json!({ "MoveColumnToMonitor": { "output": "DP-1" } }),
                json!({ "MoveColumnToWorkspace": { "reference": { "Id": 30 }, "focus": true } }),
                json!({ "MoveColumnToIndex": { "index": 1 } }),
            ]
        );

        let mon_active_ws = build_move_to_monitor_actions(42, "DP-1", None, Some(2));
        assert_eq!(
            mon_active_ws,
            vec![
                json!({ "FocusWindow": { "id": 42 } }),
                json!({ "MoveColumnToMonitor": { "output": "DP-1" } }),
                json!({ "MoveColumnToIndex": { "index": 2 } }),
            ]
        );

        let mon_append = build_move_to_monitor_actions(42, "DP-1", None, None);
        assert_eq!(
            mon_append,
            vec![
                json!({ "FocusWindow": { "id": 42 } }),
                json!({ "MoveColumnToMonitor": { "output": "DP-1" } }),
            ]
        );
    }
}
