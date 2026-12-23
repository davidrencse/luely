//! Client for any OpenAI-compatible server (Ollama, LM Studio, llama.cpp, Groq, ...).
use crate::config::Config;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

type Body = ureq::http::Response<ureq::Body>;

fn agent(timeout: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_recv_response(Some(Duration::from_secs(timeout)))
        .user_agent(concat!("luely/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{}/{path}", base.trim_end_matches('/'))
}

fn check(url: &str, result: Result<Body, ureq::Error>) -> Result<Body, String> {
    let mut response = result.map_err(|e| format!("Cannot reach {url}: {e}"))?;
    if response.status().is_success() {
        return Ok(response);
    }
    let mut text = String::new();
    let _ = response.body_mut().as_reader().take(400).read_to_string(&mut text);
    Err(format!("{url} returned {}: {text}", response.status().as_u16()))
}

pub fn list_models(base: &str, key: &str) -> Result<Vec<String>, String> {
    let url = endpoint(base, "models");
    let mut request = agent(8).get(&url);
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let body: Value =
        check(&url, request.call())?.body_mut().read_json().map_err(|e| format!("{url} sent an unexpected reply: {e}"))?;
    let models = body["data"].as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(models.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect())
}

/// Calls `on_piece` for each part of the answer until it returns false.
pub fn stream_chat(cfg: &Config, messages: &[Value], mut on_piece: impl FnMut(&str) -> bool) -> Result<(), String> {
    let model = if cfg.model.is_empty() {
        list_models(&cfg.base_url, &cfg.api_key)?
            .into_iter()
            .next()
            .ok_or_else(|| format!("{} has no models. With Ollama: ollama pull <model>", cfg.base_url))?
    } else {
        cfg.model.clone()
    };
    let url = endpoint(&cfg.base_url, "chat/completions");
    let mut request = agent(120).post(&url);
    if !cfg.api_key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", cfg.api_key));
    }
    let response = check(&url, request.send_json(json!({"model": model, "messages": messages, "stream": true})))?;
    for line in BufReader::new(response.into_body().into_reader()).lines() {
        let line = line.map_err(|e| format!("The answer stream broke: {e}"))?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" {
            break;
        }
        let event: Value = serde_json::from_str(data).map_err(|e| format!("The answer stream broke: {e}"))?;
        if !event["error"].is_null() {
            return Err(event["error"]["message"].as_str().map_or(event["error"].to_string(), String::from));
        }
        if let Some(piece) = event["choices"][0]["delta"]["content"].as_str()
            && !piece.is_empty()
            && !on_piece(piece)
        {
            break;
        }
    }
    Ok(())
}

pub fn transcribe(cfg: &Config, wav: &[u8]) -> Result<String, String> {
    let or = |a: &str, b: &str| if a.is_empty() { b.to_string() } else { a.to_string() };
    let url = endpoint(&or(&cfg.stt_base_url, &cfg.base_url), "audio/transcriptions");
    let key = or(&cfg.stt_api_key, &cfg.api_key);
    let boundary = "luely-7d1f0c52a9e84b36";
    let mut body = Vec::with_capacity(wav.len() + 600);
    for (name, value) in [("model", &*cfg.stt_model), ("response_format", "json"), ("language", &*cfg.language)] {
        if !value.is_empty() {
            body.extend(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").bytes(),
            );
        }
    }
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .bytes(),
    );
    body.extend_from_slice(wav);
    body.extend(format!("\r\n--{boundary}--\r\n").bytes());
    let mut request = agent(60).post(&url).header("Content-Type", format!("multipart/form-data; boundary={boundary}"));
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let reply: Value = check(&url, request.send(&body[..]))?.body_mut().read_json().map_err(|e| e.to_string())?;
    Ok(reply["text"].as_str().unwrap_or_default().trim().to_string())
}

/// Download to a temporary name, so an interrupted download is never taken for a model.
pub fn download(url: &str, to: &std::path::Path) -> Result<(), String> {
    let mut response = check(url, agent(30).get(url).call())?;
    let part = to.with_extension("part");
    let err = |e: std::io::Error| format!("{}: {e}", part.display());
    let mut file = std::fs::File::create(&part).map_err(err)?;
    let expected = response.body().content_length();
    let got = std::io::copy(&mut response.body_mut().as_reader(), &mut file).map_err(err)?;
    if expected.is_some_and(|n| n != got) {
        return Err(format!("The download of {url} was cut short."));
    }
    std::fs::rename(&part, to).map_err(err)
}
