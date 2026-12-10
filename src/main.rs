use base64::prelude::*;
use image::DynamicImage;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::env;
use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use webpx::{Encoder, Unstoppable};
use win_hotkeys::{HotkeyManager, VKey};
use xcap::Monitor;

const OPENCODE_GO_CHAT_COMPLETIONS_URL: &str = "https://opencode.ai/inference/go/openai/v1/chat/completions";

#[derive(Deserialize, Debug)]
struct Config {
    core: Core,
    actions: Vec<Action>,
}

#[derive(Deserialize, Debug)]
struct Core {
    avatar_url: String,
    #[serde(alias = "gemini_api_model")]
    api_model: String,
    #[serde(alias = "thinking_level")]
    reasoning_level: String,
    loading_message: String,
    system_instruction: String,
}

#[derive(Clone, Copy)]
enum ApiProvider {
    Gemini,
    OpenCodeGo,
}

impl ApiProvider {
    fn from_env() -> (Self, String) {
        if let Some(api_key) = env::var("GEMINI_API_KEY").ok().filter(|key| !key.is_empty()) {
            return (Self::Gemini, api_key);
        }
        if let Some(api_key) = env::var("OPENCODE_GO_API_KEY").ok().filter(|key| !key.is_empty()) {
            return (Self::OpenCodeGo, api_key);
        }
        eprintln!("環境変数 GEMINI_API_KEY か OPENCODE_GO_API_KEY のどちらかを設定してください");
        std::process::exit(1);
    }

    fn name(self) -> &'static str {
        match self {
            Self::Gemini => "Gemini",
            Self::OpenCodeGo => "OpenCode Go",
        }
    }
}

#[derive(Deserialize, Debug)]
struct DiscordMessageConfig {
    username: String,
    content_key: String,
    #[serde(default)]
    as_markdown_list: bool,
}

#[derive(Deserialize, Debug)]
struct Action {
    key: String,
    modifiers: Vec<String>,
    prompt: String,
    response_schema: Value,
    discord_messages: Vec<DiscordMessageConfig>,
}

fn capture_screenshot() -> Result<String, Box<dyn std::error::Error>> {
    let monitors = Monitor::all()?;
    if monitors.is_empty() {
        return Err("モニターが見つからなかった".into());
    }
    let image = monitors[0].capture_image()?;

    let rgb_image = DynamicImage::ImageRgba8(image)
        .resize(1024, 1024, image::imageops::FilterType::Triangle)
        .to_rgb8();

    let webp = Encoder::new_rgb(rgb_image.as_raw(), rgb_image.width(), rgb_image.height())
        .quality(40.0)
        .encode(Unstoppable)
        .map_err(|e| format!("WebPエンコードエラー: {:?}", e))?;

    Ok(BASE64_STANDARD.encode(&webp))
}

async fn request_gemini(
    client: &Client,
    api_key: &str,
    core: &Core,
    action: &Action,
    base64_image: &str,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let payload = json!({
        "systemInstruction": {
            "parts": [
                { "text": core.system_instruction }
            ]
        },
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": action.response_schema,
            "thinkingConfig": {
                "thinkingLevel": core.reasoning_level
            }
        },
        "contents":[{
            "parts":[
                {"text": action.prompt},
                {
                    "inlineData": {
                        "mimeType": "image/webp",
                        "data": base64_image
                    },
                    "media_resolution": {"level": "MEDIA_RESOLUTION_MEDIUM"},
                }
            ]
        }]
    });

    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
        core.api_model, api_key
    );
    let response: Value = client.post(&url).json(&payload).send().await?.json().await?;
    let Some(text) = response["candidates"][0]["content"]["parts"][0]["text"].as_str() else {
        println!("{:#?}", response);
        return Ok(None);
    };

    let parsed = match serde_json::from_str::<Value>(text) {
        Ok(parsed) => parsed,
        Err(e) => {
            println!("JSONのパースに失敗した: {}", e);
            return Ok(None);
        }
    };

    println!(
        "トークン使用量: 入力: {:?}, 出力: {:?}, 思考: {:?}, 合計: {:?}",
        response["usageMetadata"]["promptTokenCount"].to_string(),
        response["usageMetadata"]["candidatesTokenCount"].to_string(),
        response["usageMetadata"]["thoughtsTokenCount"].to_string(),
        response["usageMetadata"]["totalTokenCount"].to_string(),
    );

    Ok(Some(parsed))
}

async fn request_opencode(
    client: &Client,
    api_key: &str,
    session_id: &str,
    core: &Core,
    action: &Action,
    base64_image: &str,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let reasoning_effort = reasoning_effort(&core.reasoning_level)?;
    let schema = normalize_schema(&action.response_schema);
    let prompt = format!(
        "{}\n\n回答は次のJSONスキーマに従うJSONオブジェクトのみとし、前後に説明文やコードフェンスを含めないでください。\n{}",
        action.prompt, schema
    );

    let payload = json!({
        "model": core.api_model,
        "messages": [
            {
                "role": "system",
                "content": core.system_instruction
            },
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:image/webp;base64,{}", base64_image)
                        }
                    }
                ]
            }
        ],
        "reasoning_effort": reasoning_effort,
        "response_format": {"type": "json_object"}
    });

    let response = client
        .post(OPENCODE_GO_CHAT_COMPLETIONS_URL)
        .bearer_auth(api_key)
        .header("x-opencode-session", session_id)
        .json(&payload)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(format!("OpenCode Go API エラー ({}): {}", status, body).into());
    }
    let response: Value =
        serde_json::from_str(&body).map_err(|e| format!("OpenCode Go の応答をJSONとして読めなかった: {}: {}", e, body))?;

    let content = response["choices"][0]["message"]["content"].as_str().unwrap_or_default().trim();
    if content.is_empty() {
        println!("OpenCode Go の応答が空だった: {:#?}", response);
        return Ok(None);
    }

    let parsed = match serde_json::from_str::<Value>(content) {
        Ok(parsed) => parsed,
        Err(e) => {
            println!("JSONのパースに失敗した: {}: {}", e, content);
            return Ok(None);
        }
    };

    println!(
        "トークン使用量: 入力: {}, 出力: {}, 思考: {}, 合計: {}",
        response["usage"]["prompt_tokens"],
        response["usage"]["completion_tokens"],
        response["usage"]["completion_tokens_details"]["reasoning_tokens"],
        response["usage"]["total_tokens"],
    );

    Ok(Some(parsed))
}

// DeepSeek の Chat Completions が受け付けるのは low / high / max だけなので、Gemini 由来の値を寄せる。
fn reasoning_effort(level: &str) -> Result<&'static str, String> {
    match level {
        "minimal" | "low" => Ok("low"),
        "medium" | "high" => Ok("high"),
        "max" => Ok("max"),
        _ => Err(format!(
            "reasoning_level が不正: {}（low / medium / high / max のいずれかを指定してください）",
            level
        )),
    }
}

// 設定の responseSchema は Gemini の大文字の型名を使うため、プロンプトへ埋め込む前に JSON Schema の形へ寄せる。
fn normalize_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(object) => {
            let mut normalized = Map::new();
            for (key, value) in object {
                if key == "type"
                    && let Some(type_name) = value.as_str()
                {
                    normalized.insert(key.clone(), json!(type_name.to_ascii_lowercase()));
                    continue;
                }
                normalized.insert(key.clone(), normalize_schema(value));
            }
            Value::Object(normalized)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize_schema).collect()),
        other => other.clone(),
    }
}

// Go は会話ごとに安定したセッションIDを要求する。このツールはプロセス内を1つの会話として扱う。
fn new_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("ses_{:x}{:x}", std::process::id(), nanos)
}

async fn handle_action(
    client: &Client,
    provider: ApiProvider,
    api_key: &str,
    session_id: &str,
    webhook_url: &str,
    core: &Core,
    action: &Action,
) -> Result<(), Box<dyn std::error::Error>> {
    let base64_image = capture_screenshot()?;

    client
        .post(webhook_url)
        .json(&json!({
            "username": "Game Lens",
            "content": core.loading_message,
            "avatar_url": core.avatar_url,
        }))
        .send()
        .await?;

    let parsed = match provider {
        ApiProvider::Gemini => request_gemini(client, api_key, core, action, &base64_image).await?,
        ApiProvider::OpenCodeGo => request_opencode(client, api_key, session_id, core, action, &base64_image).await?,
    };
    let Some(parsed) = parsed else {
        return Ok(());
    };

    for msg_config in &action.discord_messages {
        let mut username = msg_config.username.clone();
        if username.starts_with('$') {
            let key = &username[1..];
            if let Some(val) = parsed.get(key)
                && let Some(s) = val.as_str()
            {
                username = s.to_string();
            }
        }

        let mut content = String::new();
        if let Some(val) = parsed.get(&msg_config.content_key) {
            if let Some(arr) = val.as_array() {
                let strings: Vec<String> = arr
                    .iter()
                    .filter_map(|v| {
                        v.as_str().map(|s| {
                            if msg_config.as_markdown_list {
                                format!("- {}", s)
                            } else {
                                s.to_string()
                            }
                        })
                    })
                    .collect();
                content = strings.join("\n");
            } else if let Some(s) = val.as_str() {
                content = s.to_string();
            } else {
                content = val.to_string();
            }
        }

        client
            .post(webhook_url)
            .json(&json!({
                "username": username,
                "content": content,
                "avatar_url": core.avatar_url
            }))
            .send()
            .await?;
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (provider, api_key) = ApiProvider::from_env();
    let webhook_url = env::var("DISCORD_WEBHOOK_URL").expect("環境変数 DISCORD_WEBHOOK_URLが空っぽだぞ");

    let args: Vec<String> = env::args().collect();
    let config_path = if args.len() > 1 { &args[1] } else { "config.toml" };

    let config_str = fs::read_to_string(config_path).unwrap_or_else(|e| {
        eprintln!("{} の読み込みに失敗した: {}", config_path, e);
        std::process::exit(1);
    });
    let config: Config = toml::from_str(&config_str).unwrap_or_else(|e| {
        eprintln!("{} のパースに失敗した: {}", config_path, e);
        std::process::exit(1);
    });

    println!("使用API: {} ({})", provider.name(), config.core.api_model);

    let client = Client::builder()
        .user_agent(concat!("game-lens/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let session_id = new_session_id();

    let (tx, mut rx) = mpsc::channel::<usize>(10);

    let config = Arc::new(config);

    let config_clone = Arc::clone(&config);
    thread::spawn(move || {
        let mut hkm = HotkeyManager::new();

        for (index, action) in config_clone.actions.iter().enumerate() {
            let trigger_key = match VKey::from_keyname(&action.key) {
                Ok(k) => k,
                Err(_) => {
                    eprintln!("無効なキー名 ({}): {}", index, action.key);
                    continue;
                }
            };

            let mut modifiers = Vec::new();
            let mut has_invalid_mod = false;
            for mod_str in &action.modifiers {
                match VKey::from_keyname(mod_str) {
                    Ok(k) => modifiers.push(k),
                    Err(_) => {
                        eprintln!("無効な修飾キー名: {}", mod_str);
                        has_invalid_mod = true;
                    }
                }
            }
            if has_invalid_mod {
                continue;
            }

            let tx_clone = tx.clone();
            if let Err(e) = hkm.register_hotkey(trigger_key, &modifiers, move || if tx_clone.blocking_send(index).is_err() {}) {
                eprintln!("ホットキーの登録に失敗した ({:?} + {:?}): {}", trigger_key, modifiers, e);
            }
        }

        println!("ホットキー押下待ち");

        hkm.event_loop();
    });

    while let Some(index) = rx.recv().await {
        println!("翻訳処理開始");

        if config.actions.get(index).is_none() {
            continue;
        }

        let client = client.clone();
        let api_key = api_key.clone();
        let session_id = session_id.clone();
        let webhook_url = webhook_url.clone();
        let config = Arc::clone(&config);

        tokio::spawn(async move {
            if let Err(e) = handle_action(
                &client,
                provider,
                &api_key,
                &session_id,
                &webhook_url,
                &config.core,
                &config.actions[index],
            )
            .await
            {
                eprintln!("実行エラー: {}", e);
            }
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_config_keys() {
        let config: Config = toml::from_str(
            r#"
actions = []

[core]
avatar_url = "avatar"
gemini_api_model = "gemini-3.5-flash-lite"
thinking_level = "medium"
loading_message = "loading"
system_instruction = "instruction"
"#,
        )
        .unwrap();

        assert_eq!(config.core.api_model, "gemini-3.5-flash-lite");
        assert_eq!(config.core.reasoning_level, "medium");
    }

    #[test]
    fn maps_reasoning_level_to_deepseek_effort() {
        assert_eq!(reasoning_effort("minimal").unwrap(), "low");
        assert_eq!(reasoning_effort("low").unwrap(), "low");
        assert_eq!(reasoning_effort("medium").unwrap(), "high");
        assert_eq!(reasoning_effort("high").unwrap(), "high");
        assert_eq!(reasoning_effort("max").unwrap(), "max");
        assert!(reasoning_effort("unknown").is_err());
    }
}
