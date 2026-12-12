use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use log::warn;
use serde_json::{json, Value};
use std::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};
use tungstenite::{Bytes, Utf8Bytes};

use super::{sanitized_websocket_connect_error, websocket_url};

const CHUNK_SIZE: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const PIPELINE_LIST_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(1200);

pub async fn transcribe_pcm(
    ha_url: &str,
    ha_token: &str,
    pipeline_id: Option<&str>,
    sample_rate: u32,
    timeout_s: u64,
    pcm: &[u8],
) -> Result<String> {
    let mut last_error = None;
    for attempt in 1..=2 {
        match transcribe_pcm_once(ha_url, ha_token, pipeline_id, sample_rate, timeout_s, pcm).await
        {
            Ok(text) => return Ok(text),
            Err(error) if attempt == 1 && is_retryable_assist_error(&error) => {
                warn!(
                    "HA Assist STT transient error, retrying once in {:?}: {}",
                    TRANSIENT_RETRY_DELAY, error
                );
                last_error = Some(error);
                tokio::time::sleep(TRANSIENT_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("HA Assist STT не вернул результат")))
}

async fn transcribe_pcm_once(
    ha_url: &str,
    ha_token: &str,
    pipeline_id: Option<&str>,
    sample_rate: u32,
    timeout_s: u64,
    pcm: &[u8],
) -> Result<String> {
    let (ws_stream, _) =
        tokio::time::timeout(CONNECT_TIMEOUT, connect_async(websocket_url(ha_url)?))
            .await
            .with_context(|| {
                format!(
                    "Timeout подключения к HA Assist WebSocket после {}с",
                    CONNECT_TIMEOUT.as_secs()
                )
            })?
            .map_err(sanitized_websocket_connect_error)
            .context("Не удалось подключиться к HA Assist WebSocket")?;
    let (mut write, mut read) = ws_stream.split();

    authenticate(&mut write, &mut read, ha_token).await?;
    let pipeline_id = select_pipeline(&mut write, &mut read, pipeline_id).await?;
    let handler_id = start_stt_run(
        &mut write,
        &mut read,
        pipeline_id.as_deref(),
        sample_rate,
        timeout_s,
    )
    .await?;

    send_pcm(&mut write, handler_id, pcm).await?;
    wait_for_stt_result(&mut read, timeout_s).await
}

async fn authenticate<W, R>(write: &mut W, read: &mut R, ha_token: &str) -> Result<()>
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let msg = next_json_with_timeout(read, AUTH_TIMEOUT, "ожидание auth_required").await?;
    if msg["type"].as_str() != Some("auth_required") {
        return Err(anyhow!("HA WebSocket не запросил авторизацию"));
    }

    write
        .send(Message::Text(Utf8Bytes::from(
            json!({"type": "auth", "access_token": ha_token}).to_string(),
        )))
        .await?;

    let msg = next_json_with_timeout(read, AUTH_TIMEOUT, "ожидание auth_ok").await?;
    match msg["type"].as_str() {
        Some("auth_ok") => Ok(()),
        Some("auth_invalid") => Err(anyhow!("HA WebSocket отклонил токен")),
        other => Err(anyhow!("Неожиданный ответ авторизации HA: {:?}", other)),
    }
}

async fn select_pipeline<W, R>(
    write: &mut W,
    read: &mut R,
    configured_pipeline: Option<&str>,
) -> Result<Option<String>>
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    if let Some(pipeline) = configured_pipeline.filter(|value| !value.trim().is_empty()) {
        return Ok(Some(pipeline.to_string()));
    }

    write
        .send(Message::Text(Utf8Bytes::from(
            json!({"id": 1, "type": "assist_pipeline/pipeline/list"}).to_string(),
        )))
        .await?;

    let response = next_json_with_timeout(
        read,
        PIPELINE_LIST_TIMEOUT,
        "получение списка Assist pipeline",
    )
    .await?;
    if response["success"].as_bool() != Some(true) {
        return Err(anyhow!(
            "Home Assistant не вернул список Assist pipeline: {}",
            format_ws_result_error(&response)
        ));
    }

    let result = &response["result"];
    if let Some(id) = result["preferred_pipeline"].as_str() {
        return Ok(Some(id.to_string()));
    }
    if let Some(id) = result["preferred_pipeline_id"].as_str() {
        return Ok(Some(id.to_string()));
    }
    if let Some(id) = result["default_pipeline"].as_str() {
        return Ok(Some(id.to_string()));
    }
    if let Some(id) = result["default_pipeline_id"].as_str() {
        return Ok(Some(id.to_string()));
    }

    let first = result["pipelines"]
        .as_array()
        .and_then(|pipelines| pipelines.first())
        .and_then(|pipeline| pipeline["id"].as_str())
        .map(ToString::to_string);

    first
        .map(Some)
        .ok_or_else(|| anyhow!("В Home Assistant не найден ни один Assist pipeline"))
}

async fn start_stt_run<W, R>(
    write: &mut W,
    read: &mut R,
    pipeline_id: Option<&str>,
    sample_rate: u32,
    timeout_s: u64,
) -> Result<u8>
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let mut body = json!({
        "id": 2,
        "type": "assist_pipeline/run",
        "start_stage": "stt",
        "end_stage": "stt",
        "input": {
            "sample_rate": sample_rate
        },
        "timeout": timeout_s
    });
    if let Some(pipeline_id) = pipeline_id {
        body["pipeline"] = json!(pipeline_id);
    }

    write
        .send(Message::Text(Utf8Bytes::from(body.to_string())))
        .await?;

    let mut handler_id = None;
    let mut stt_started = false;
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;

    while tokio::time::Instant::now() < deadline {
        let msg = next_json_until(read, deadline, "запуск HA Assist STT pipeline").await?;
        if msg["type"].as_str() == Some("result") && msg["success"].as_bool() == Some(false) {
            return Err(anyhow!(
                "Не удалось запустить HA Assist STT pipeline: {}",
                format_ws_result_error(&msg)
            ));
        }

        if msg["type"].as_str() == Some("event") {
            let event = &msg["event"];
            match event["type"].as_str() {
                Some("run-start") => {
                    handler_id = event["data"]["runner_data"]["stt_binary_handler_id"]
                        .as_u64()
                        .and_then(|value| u8::try_from(value).ok());
                }
                Some("stt-start") => {
                    stt_started = true;
                    if let Some(handler_id) = handler_id {
                        return Ok(handler_id);
                    }
                }
                Some("error") | Some("stt-failed") => {
                    return Err(anyhow!(
                        "HA Assist STT вернул ошибку: {}",
                        format_pipeline_error(event)
                    ));
                }
                _ => {}
            }
        }

        if stt_started {
            if let Some(handler_id) = handler_id {
                return Ok(handler_id);
            }
        }
    }

    Err(anyhow!(
        "HA Assist STT pipeline не прислал stt_binary_handler_id"
    ))
}

async fn send_pcm<W>(write: &mut W, handler_id: u8, pcm: &[u8]) -> Result<()>
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
{
    for chunk in pcm.chunks(CHUNK_SIZE) {
        let mut payload = Vec::with_capacity(chunk.len() + 1);
        payload.push(handler_id);
        payload.extend_from_slice(chunk);
        write.send(Message::Binary(Bytes::from(payload))).await?;
    }

    write
        .send(Message::Binary(Bytes::from(vec![handler_id])))
        .await?;
    Ok(())
}

async fn wait_for_stt_result<R>(read: &mut R, timeout_s: u64) -> Result<String>
where
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_s);

    while tokio::time::Instant::now() < deadline {
        let msg = next_json_until(read, deadline, "ожидание результата HA Assist STT").await?;
        if msg["type"].as_str() != Some("event") {
            continue;
        }

        let event = &msg["event"];
        match event["type"].as_str() {
            Some("stt-end") => {
                if let Some(text) = find_text(event) {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Ok(text.to_string());
                    }
                }
                return Err(anyhow!("HA Assist STT вернул пустой текст"));
            }
            Some("stt-failed") | Some("error") | Some("run-end") => {
                let detail = format_pipeline_error(event);
                if detail != "без подробностей" {
                    return Err(anyhow!("HA Assist STT ошибка: {}", detail));
                }
                return Err(anyhow!("HA Assist STT не смог распознать речь"));
            }
            _ => {}
        }
    }

    Err(anyhow!("HA Assist STT timeout после {}с", timeout_s))
}

async fn next_json<R>(read: &mut R) -> Result<Value>
where
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    loop {
        let msg = read
            .next()
            .await
            .context("HA WebSocket закрыл соединение")??;
        if !msg.is_text() {
            continue;
        }

        return serde_json::from_str(msg.to_text()?).context("Не удалось разобрать HA WS JSON");
    }
}

async fn next_json_with_timeout<R>(
    read: &mut R,
    timeout: Duration,
    stage: &'static str,
) -> Result<Value>
where
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    tokio::time::timeout(timeout, next_json(read))
        .await
        .with_context(|| format!("HA Assist WebSocket timeout: {}", stage))?
}

async fn next_json_until<R>(
    read: &mut R,
    deadline: tokio::time::Instant,
    stage: &'static str,
) -> Result<Value>
where
    R: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(anyhow!("HA Assist WebSocket timeout: {}", stage));
    }

    next_json_with_timeout(read, deadline - now, stage).await
}

fn find_text(value: &Value) -> Option<&str> {
    value["data"]["stt_output"]["text"]
        .as_str()
        .or_else(|| value["data"]["text"].as_str())
        .or_else(|| value["data"]["message"].as_str())
        .or_else(|| value["data"]["error"].as_str())
}

fn format_ws_result_error(value: &Value) -> String {
    let error = &value["error"];
    let code = error["code"].as_str();
    let message = error["message"].as_str();

    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code.to_string(),
        (None, Some(message)) => message.to_string(),
        (None, None) => compact_json(value),
    }
}

fn format_pipeline_error(event: &Value) -> String {
    let code = event["data"]["code"]
        .as_str()
        .or_else(|| event["code"].as_str());
    let message = event["data"]["message"]
        .as_str()
        .or_else(|| event["data"]["error"].as_str())
        .or_else(|| event["message"].as_str())
        .or_else(|| find_text(event));

    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(code), None) => code.to_string(),
        (None, Some(message)) => message.to_string(),
        (None, None) => "без подробностей".to_string(),
    }
}

fn compact_json(value: &Value) -> String {
    let text = value.to_string();
    const MAX_LEN: usize = 400;
    if text.len() <= MAX_LEN {
        text
    } else {
        let mut end = MAX_LEN;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &text[..end])
    }
}

fn is_retryable_assist_error(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_lowercase();
    [
        "timeout",
        "timed out",
        "закрыл соединение",
        "connection reset",
        "connection refused",
        "connection closed",
        "connection aborted",
        "unexpected eof",
        "broken pipe",
        "failed to lookup address",
        "dns",
        "temporarily unavailable",
        "не удалось подключиться",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tungstenite::handshake::server::{Request, Response};

    #[tokio::test]
    async fn transcribe_pcm_preserves_the_proxy_path_in_the_websocket_request() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ha_url = format!(
            "http://user:password@{}/edge/http%2Fcore/?secret=query#fragment",
            listener.local_addr()?
        );
        let server = async {
            let (stream, _) = listener.accept().await?;
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    assert_eq!(request.uri().path(), "/edge/http%2Fcore/api/websocket");
                    assert!(request.uri().query().is_none());
                    assert!(!request.headers().contains_key("authorization"));
                    Ok(response)
                },
            )
            .await?;
            socket
                .send(Message::Text(
                    json!({"type": "auth_required"}).to_string().into(),
                ))
                .await?;
            assert_eq!(
                next_json(&mut socket).await?,
                json!({
                    "type": "auth",
                    "access_token": "fixture-token"
                })
            );
            socket
                .send(Message::Text(json!({"type": "auth_ok"}).to_string().into()))
                .await?;
            let run = next_json(&mut socket).await?;
            assert_eq!(run["type"], "assist_pipeline/run");
            assert_eq!(run["start_stage"], "stt");
            assert_eq!(run["end_stage"], "stt");
            for event in [
                json!({"type": "run-start", "data": {"runner_data": {"stt_binary_handler_id": 7}}}),
                json!({"type": "stt-start"}),
            ] {
                socket
                    .send(Message::Text(
                        json!({"type": "event", "event": event}).to_string().into(),
                    ))
                    .await?;
            }
            for bytes in [&[7, 1, 2][..], &[7][..]] {
                assert_eq!(
                    socket.next().await.context("Missing PCM frame")??,
                    Message::Binary(Bytes::copy_from_slice(bytes))
                );
            }
            socket
                .send(Message::Text(
                    json!({
                        "type": "event", "event": {
                            "type": "stt-end", "data": {"stt_output": {"text": "test speech"}}
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (text, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                transcribe_pcm_once(
                    &ha_url,
                    "fixture-token",
                    Some("pipeline"),
                    16000,
                    5,
                    &[1, 2]
                ),
                server
            )
        })
        .await??;
        assert_eq!(text, "test speech");
        Ok(())
    }

    #[test]
    fn compact_json_preserves_short_values_and_truncates_at_utf8_boundaries() {
        for text in ["".to_string(), "a".repeat(397), "a".repeat(398)] {
            let value = serde_json::json!(text);
            assert_eq!(compact_json(&value), value.to_string());
        }
        for text in [
            "a".repeat(399),
            "я".repeat(300),
            "🌍".repeat(110),
            format!("{}🌍кириллица", "a".repeat(397)),
        ] {
            let value = serde_json::json!(text);
            let compact = compact_json(&value);
            let body = compact.strip_suffix("...").unwrap();
            assert!(body.len() <= 400);
            assert!(value.to_string().starts_with(body));
            // Exercise the actual HA error formatting path, then another response.
            assert_eq!(format_ws_result_error(&value), compact);
            assert_eq!(format_ws_result_error(&serde_json::json!({})), "{}");
        }
    }

    #[test]
    fn retryable_assist_errors_are_network_only() {
        assert!(is_retryable_assist_error(&anyhow!(
            "HA WebSocket закрыл соединение"
        )));
        assert!(is_retryable_assist_error(&anyhow!(
            "Timeout подключения к HA Assist WebSocket"
        )));
        assert!(!is_retryable_assist_error(&anyhow!(
            "validation-error: the pipeline does not support speech-to-text"
        )));
        assert!(!is_retryable_assist_error(&anyhow!(
            "HA Assist STT вернул пустой текст"
        )));
    }
}
