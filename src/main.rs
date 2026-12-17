use base64::prelude::*;
use image::DynamicImage;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tokio::sync::mpsc;
use webpx::{Encoder, Unstoppable};
use win_hotkeys::{HotkeyManager, VKey};
use xcap::Monitor;

#[derive(Deserialize, Debug)]
struct Config {
    core: Core,
    actions: Vec<Action>,
}
#[derive(Deserialize, Debug)]
struct Core {
    avatar_url: String,
    gemini_api_model: String,
    thinking_level: String,
    loading_message: String,
    system_instruction: String,
}

#[derive(Clone)]
enum ApiConfig {
    Gemini { api_key: String },
    AgentPlatform { api_key: String, project_id: String },
}

impl ApiConfig {
    fn select(
        gemini_api_key: Option<String>,
        agent_platform_api_key: Option<String>,
        google_cloud_project: Option<String>,
    ) -> Result<Self, String> {
        if let Some(api_key) = gemini_api_key.filter(|key| !key.is_empty()) {
            return Ok(Self::Gemini { api_key });
        }
        if let Some(api_key) = agent_platform_api_key.filter(|key| !key.is_empty()) {
            let project_id = google_cloud_project
                .filter(|project_id| !project_id.is_empty())
                .ok_or_else(|| "環境変数 GOOGLE_CLOUD_PROJECT が設定されていません".to_string())?;
            return Ok(Self::AgentPlatform { api_key, project_id });
        }
        Err("環境変数 GEMINI_API_KEY か AGENT_PLATFORM_API_KEY のどちらかを設定してください".to_string())
    }

    fn from_env() -> Result<Self, String> {
        Self::select(
            env::var("GEMINI_API_KEY").ok(),
            env::var("AGENT_PLATFORM_API_KEY").ok(),
            env::var("GOOGLE_CLOUD_PROJECT").ok(),
        )
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Gemini { .. } => "Gemini",
            Self::AgentPlatform { .. } => "Gemini Enterprise Agent Platform",
        }
    }

    fn url(&self, model: &str) -> String {
        match self {
            Self::Gemini { api_key } => format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                model, api_key
            ),
            Self::AgentPlatform { project_id, .. } => format!(
                "https://aiplatform.googleapis.com/v1/projects/{}/locations/global/publishers/google/models/{}:generateContent",
                project_id, model
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pricing {
    prompt_usd_per_token: f64,
    completion_usd_per_token: f64,
    usd_jpy: f64,
}

impl Pricing {
    fn cost_yen(&self, prompt_tokens: u64, output_tokens: u64) -> f64 {
        (prompt_tokens as f64 * self.prompt_usd_per_token + output_tokens as f64 * self.completion_usd_per_token) * self.usd_jpy
    }
}

async fn fetch_model_pricing(client: &Client, model: &str) -> Result<(f64, f64), String> {
    let model_id = format!("google/{}", model);
    let mut url = reqwest::Url::parse("https://openrouter.ai/api/v1/models").expect("OpenRouter の URL が無効");
    url.query_pairs_mut().append_pair("q", model);
    let response = client
        .get(url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("OpenRouter の価格を取得できなかった ({}): {}", model_id, e))?;
    if !response.status().is_success() {
        return Err(format!("OpenRouter の価格取得が {} を返した ({})", response.status(), model_id));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|e| format!("OpenRouter の価格レスポンスを解釈できなかった ({}): {}", model_id, e))?;
    model_price(&body, &model_id)
}

fn model_price(body: &Value, model_id: &str) -> Result<(f64, f64), String> {
    let pricing = body["data"]
        .as_array()
        .and_then(|models| models.iter().find(|model| model["id"].as_str() == Some(model_id)))
        .map(|model| &model["pricing"])
        .ok_or_else(|| format!("OpenRouter に {} の価格が見つからなかった", model_id))?;
    let prompt =
        parse_usd_per_token(&pricing["prompt"]).ok_or_else(|| format!("OpenRouter の {} の入力単価を解釈できなかった", model_id))?;
    let completion =
        parse_usd_per_token(&pricing["completion"]).ok_or_else(|| format!("OpenRouter の {} の出力単価を解釈できなかった", model_id))?;
    Ok((prompt, completion))
}

fn parse_usd_per_token(value: &Value) -> Option<f64> {
    let price: f64 = value.as_str()?.parse().ok()?;
    (price.is_finite() && price >= 0.0).then_some(price)
}

async fn fetch_usd_jpy(client: &Client) -> Result<f64, String> {
    let response = client
        .get("https://api.frankfurter.dev/v2/rate/usd/jpy")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("Frankfurter の為替レートを取得できなかった: {}", e))?;
    if !response.status().is_success() {
        return Err(format!("Frankfurter の為替レート取得が {} を返した", response.status()));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|e| format!("Frankfurter の為替レートを解釈できなかった: {}", e))?;
    body["rate"]
        .as_f64()
        .filter(|rate| rate.is_finite() && *rate > 0.0)
        .ok_or_else(|| "Frankfurter の USD/JPY レートを解釈できなかった".to_string())
}

async fn fetch_pricing(client: &Client, model: &str) -> Option<Pricing> {
    let (model_pricing, usd_jpy) = tokio::join!(fetch_model_pricing(client, model), fetch_usd_jpy(client));
    let (prompt_usd_per_token, completion_usd_per_token) = match model_pricing {
        Ok(pricing) => pricing,
        Err(error) => {
            eprintln!("金額は表示しない: {}", error);
            return None;
        }
    };
    let usd_jpy = match usd_jpy {
        Ok(rate) => rate,
        Err(error) => {
            eprintln!("金額は表示しない: {}", error);
            return None;
        }
    };
    Some(Pricing {
        prompt_usd_per_token,
        completion_usd_per_token,
        usd_jpy,
    })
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

async fn castg(
    client: &Client,
    api: &ApiConfig,
    webhook_url: &str,
    core: &Core,
    action: &Action,
    pricing: Option<Pricing>,
) -> Result<(), Box<dyn std::error::Error>> {
    let base64_image = {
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

        // fs::write("optimized.webp", &webp).unwrap();

        BASE64_STANDARD.encode(&webp)
    };

    client
        .post(webhook_url)
        .json(&json!({
            "username": "Game Lens",
            "content": core.loading_message,
            "avatar_url": core.avatar_url,
        }))
        .send()
        .await?;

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
                "thinkingLevel": core.thinking_level
            }
        },
        "contents":[{
            "role": "user",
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

    let mut request = client.post(api.url(&core.gemini_api_model)).json(&payload);
    if let ApiConfig::AgentPlatform { api_key, .. } = api {
        request = request.header("x-goog-api-key", api_key);
    }
    let response: serde_json::Value = request.send().await?.json().await?;
    let usage = &response["usageMetadata"];
    if usage.is_object() {
        let prompt_tokens = usage["promptTokenCount"].as_u64().unwrap_or(0);
        let candidate_tokens = usage["candidatesTokenCount"].as_u64().unwrap_or(0);
        let thought_tokens = usage["thoughtsTokenCount"].as_u64().unwrap_or(0);
        let total_tokens = usage["totalTokenCount"].as_u64().unwrap_or(0);
        let mut message = format!(
            "トークン使用量: 入力: {}, 出力: {}, 思考: {}, 合計: {}",
            prompt_tokens, candidate_tokens, thought_tokens, total_tokens
        );
        if let Some(pricing) = pricing {
            let output_tokens = candidate_tokens.saturating_add(thought_tokens);
            message.push_str(&format!(", 概算: ¥{:.2}", pricing.cost_yen(prompt_tokens, output_tokens)));
        }
        println!("{}", message);
    }
    if let Some(text) = response["candidates"][0]["content"]["parts"][0]["text"].as_str() {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(parsed) => {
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
            }
            Err(e) => {
                println!("JSONのパースに失敗した: {}", e);
            }
        }
    } else {
        println!("{:#?}", response);
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api = ApiConfig::from_env().unwrap_or_else(|message| {
        eprintln!("{}", message);
        std::process::exit(1);
    });
    let webhook_url = env::var("DISCORD_WEBHOOK_URL").expect("環境変数 DISCORD_WEBHOOK_URLが空っぽだぞ");
    let free_tier = matches!(&api, ApiConfig::Gemini { .. }) && env::var("GEMINI_FREE_TIER").is_ok_and(|value| value == "1");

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

    let client = Client::new();
    println!("使用API: {}", api.name());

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

    let pricing = if free_tier {
        // 無料枠では課金されないため、単価とレートの取得を省いて0円として扱う
        Some(Pricing {
            prompt_usd_per_token: 0.0,
            completion_usd_per_token: 0.0,
            usd_jpy: 1.0,
        })
    } else {
        fetch_pricing(&client, &config.core.gemini_api_model).await
    };

    while let Some(index) = rx.recv().await {
        println!("翻訳処理開始");

        if config.actions.get(index).is_none() {
            continue;
        }

        let client = client.clone();
        let api = api.clone();
        let webhook_url = webhook_url.clone();
        let config = Arc::clone(&config);

        tokio::spawn(async move {
            if let Err(e) = castg(&client, &api, &webhook_url, &config.core, &config.actions[index], pricing).await {
                eprintln!("実行エラー: {}", e);
            }
        });
    }

    Ok(())
}
