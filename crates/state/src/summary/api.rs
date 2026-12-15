use std::collections::HashSet;

use gh_rustop_store::settings::SummaryProvider::{self, *};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use super::{INVALID, ModelListReply, Reply, SummaryModel, normalize_models};

const LIST_INVALID: &str = "Couldn't read the model list from the provider.";
const NO_MODELS: &str = "No compatible models returned by the provider.";
const MAX_PAGES: usize = 10;

fn client() -> Result<Client, &'static str> {
    Client::builder().redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "Couldn't start the API client.")
}

fn request(client: &Client, provider: SummaryProvider, model: &str, prompt: &str, key: &str) -> RequestBuilder {
    match provider {
        OpenAi => client
            .post("https://api.openai.com/v1/responses")
            .bearer_auth(key)
            .json(&json!({"model":model, "input":prompt, "max_output_tokens":1024, "store":false})),
        Anthropic => client
            .post("https://api.anthropic.com/v1/messages")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&json!({"model":model, "messages":[{"role":"user","content":prompt}], "max_tokens":1024})),
        Google => client
            .post(format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"))
            .header("x-goog-api-key", key)
            .json(&json!({"contents":[{"parts":[{"text":prompt}]}], "generationConfig":{"maxOutputTokens":1024}})),
    }
}

fn models_request(client: &Client, provider: SummaryProvider, key: &str, cursor: Option<&str>) -> Result<RequestBuilder, &'static str> {
    match provider {
        OpenAi => Ok(client.get("https://api.openai.com/v1/models").bearer_auth(key)),
        Anthropic => {
            let mut params = vec![("limit", "1000")];
            if let Some(after_id) = cursor {
                params.push(("after_id", after_id));
            }
            let url = reqwest::Url::parse_with_params("https://api.anthropic.com/v1/models", &params).map_err(|_| LIST_INVALID)?;
            Ok(client.get(url).header("x-api-key", key).header("anthropic-version", "2023-06-01"))
        }
        Google => {
            let mut params = vec![("pageSize", "1000")];
            if let Some(page_token) = cursor {
                params.push(("pageToken", page_token));
            }
            let url = reqwest::Url::parse_with_params("https://generativelanguage.googleapis.com/v1beta/models", &params).map_err(|_| LIST_INVALID)?;
            Ok(client.get(url).header("x-goog-api-key", key))
        }
    }
}

fn extract(provider: SummaryProvider, body: &Value) -> Option<&str> {
    match provider {
        OpenAi => body["output"].as_array()?.iter().find(|item| item["type"] == "message")?["content"]
            .as_array()?
            .iter()
            .find(|part| part["type"] == "output_text")?["text"]
            .as_str(),
        Anthropic => body["content"].as_array()?.iter().find(|part| part["type"] == "text")?["text"].as_str(),
        Google => {
            body["candidates"][0]["content"]["parts"].as_array()?.iter().find(|part| part["thought"] != true && part["text"].is_string())?["text"].as_str()
        }
    }
}

fn is_supported_openai_model(id: &str) -> bool {
    let base = id.strip_prefix("ft:").and_then(|rest| rest.split(':').next()).unwrap_or(id);
    let lower = base.to_ascii_lowercase();
    let bad_prefix = ["whisper", "tts-", "dall-e", "sora", "babbage-", "davinci-", "curie-", "ada-", "text-", "code-"];
    let bad_sub = ["embedding", "-tts", "-transcribe", "-audio", "realtime", "-image", "moderation", "-instruct"];
    !bad_prefix.iter().any(|p| lower.starts_with(p)) && !bad_sub.iter().any(|s| lower.contains(s))
}

fn is_supported_google_model(id: &str, methods: Option<&[Value]>) -> bool {
    if !methods.is_some_and(|list| list.iter().any(|m| m.as_str() == Some("generateContent"))) {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    let bad_prefix = ["imagen-", "veo-", "lyria-", "aqa"];
    let bad_sub = ["embedding", "-tts", "-image", "-audio", "robotics"];
    !bad_prefix.iter().any(|p| lower.starts_with(p)) && !bad_sub.iter().any(|s| lower.contains(s))
}

fn parse_models_page(provider: SummaryProvider, body: &Value) -> Result<(Vec<(i64, SummaryModel)>, Option<String>), &'static str> {
    match provider {
        OpenAi => {
            let items = body["data"].as_array().ok_or(LIST_INVALID)?;
            let models = items
                .iter()
                .filter_map(|item| {
                    let id = item["id"].as_str()?.trim();
                    if id.is_empty() || !is_supported_openai_model(id) {
                        return None;
                    }
                    let created = item["created"].as_i64().unwrap_or(0);
                    Some((created, SummaryModel { id: id.to_owned(), label: id.to_owned() }))
                })
                .collect();
            Ok((models, None))
        }
        Anthropic => {
            let items = body["data"].as_array().ok_or(LIST_INVALID)?;
            let models = items
                .iter()
                .filter_map(|item| {
                    let id = item["id"].as_str()?.trim();
                    if id.is_empty() {
                        return None;
                    }
                    let label = item["display_name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
                    Some((0, SummaryModel { id: id.to_owned(), label: label.to_owned() }))
                })
                .collect();
            let next = (body["has_more"].as_bool() == Some(true))
                .then(|| body["last_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
                .flatten();
            Ok((models, next))
        }
        Google => {
            let items = body["models"].as_array().ok_or(LIST_INVALID)?;
            let models = items
                .iter()
                .filter_map(|item| {
                    let raw = item["name"].as_str()?.trim();
                    let id = raw.strip_prefix("models/").unwrap_or(raw).trim();
                    if id.is_empty() || !is_supported_google_model(id, item["supportedGenerationMethods"].as_array().map(Vec::as_slice)) {
                        return None;
                    }
                    let label = item["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
                    Some((0, SummaryModel { id: id.to_owned(), label: label.to_owned() }))
                })
                .collect();
            let next = body["nextPageToken"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            Ok((models, next))
        }
    }
}

pub(super) async fn generate(provider: SummaryProvider, model: &str, prompt: &str, key: &str) -> Reply {
    let client = client()?;
    let response = request(&client, provider, model, prompt, key).send().await.map_err(|_| "Couldn't reach the provider. Check your connection.")?;
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err("Check your API key and model access in Settings → AI summaries."),
        StatusCode::TOO_MANY_REQUESTS => return Err("Provider rate or quota limit reached. Try again later."),
        status if !status.is_success() => return Err("Provider rejected the request. Check your key and model."),
        _ => {}
    }
    let body = response.json::<Value>().await.map_err(|_| INVALID)?;
    extract(provider, &body).map(str::to_owned).ok_or(INVALID)
}

pub(super) async fn list_models(provider: SummaryProvider, key: &str) -> ModelListReply {
    let client = client()?;
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut collected: Vec<(i64, SummaryModel)> = Vec::new();
    for _ in 0..MAX_PAGES {
        let response =
            models_request(&client, provider, key, cursor.as_deref())?.send().await.map_err(|_| "Couldn't reach the provider. Check your connection.")?;
        match response.status() {
            StatusCode::UNAUTHORIZED => return Err("Check your API key in Settings → AI summaries."),
            StatusCode::FORBIDDEN => return Err("API key lacks permission to list models. Enter a model ID below or update key permissions."),
            StatusCode::TOO_MANY_REQUESTS => return Err("Provider rate or quota limit reached. Try again later."),
            status if !status.is_success() => return Err("Couldn't load models from the provider. Check your API key."),
            _ => {}
        }
        let body = response.json::<Value>().await.map_err(|_| LIST_INVALID)?;
        let (page, next) = parse_models_page(provider, &body)?;
        collected.extend(page);
        match next {
            Some(token) if seen_cursors.insert(token.clone()) => cursor = Some(token),
            _ => break,
        }
    }
    if provider == OpenAi {
        collected.sort_by(|(ca, a), (cb, b)| cb.cmp(ca).then_with(|| a.id.cmp(&b.id)));
    }
    let models = normalize_models(provider, true, collected.into_iter().map(|(_, m)| m).collect());
    if models.is_empty() {
        return Err(NO_MODELS);
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_stay_in_headers_and_models_reach_the_expected_api() {
        let client = Client::new();
        for (provider, host, header, field) in [
            (OpenAi, "api.openai.com", "authorization", "/input"),
            (Anthropic, "api.anthropic.com", "x-api-key", "/messages/0/content"),
            (Google, "generativelanguage.googleapis.com", "x-goog-api-key", "/contents/0/parts/0/text"),
        ] {
            let req = request(&client, provider, "chosen", "changes", "placeholder").build().unwrap();
            let body: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(req.url().host_str(), Some(host));
            assert!(req.headers().contains_key(header));
            assert!(req.url().query().is_none() && !body.to_string().contains("placeholder"));
            assert_eq!(body.pointer(field).unwrap(), "changes");
            if provider == Google {
                assert!(req.url().path().ends_with("/chosen:generateContent"));
            } else {
                assert_eq!(body["model"], "chosen");
            }
        }
    }

    #[test]
    fn model_list_requests_keep_keys_in_headers_and_support_pagination() {
        let client = Client::new();
        for (provider, host, path, header, cursor_param) in [
            (OpenAi, "api.openai.com", "/v1/models", "authorization", None),
            (Anthropic, "api.anthropic.com", "/v1/models", "x-api-key", Some("after_id=tok")),
            (Google, "generativelanguage.googleapis.com", "/v1beta/models", "x-goog-api-key", Some("pageToken=tok")),
        ] {
            let req = models_request(&client, provider, "placeholder", Some("tok")).unwrap().build().unwrap();
            assert_eq!(req.url().host_str(), Some(host));
            assert_eq!(req.url().path(), path);
            assert!(req.headers().contains_key(header));
            assert!(!req.url().as_str().contains("placeholder"));
            if let Some(expected) = cursor_param {
                assert!(req.url().query().is_some_and(|q| q.contains(expected)));
            }
        }
    }

    #[test]
    fn parses_model_lists_and_pagination_for_every_api_provider() {
        let (openai, next) = parse_models_page(
            OpenAi,
            &json!({
                "data": [
                    {"id": "gpt-old", "created": 10},
                    {"id": "ft:gpt-5:org:my-audio-helper:1", "created": 20},
                    {"id": "gpt-image-1.5", "created": 99},
                    {"id": "sora-2", "created": 98},
                    {"id": "gpt-4o-mini-tts", "created": 97},
                    {"id": "gpt-4o-transcribe", "created": 96},
                    {"id": "gpt-realtime", "created": 95},
                    {"id": "text-embedding-3-large", "created": 94},
                    {"id": "omni-moderation-latest", "created": 93},
                    {"id": "whisper-1", "created": 92},
                    {"id": "dall-e-3", "created": 91},
                    {"id": "davinci-002", "created": 90},
                    {"id": "gpt-3.5-turbo-instruct", "created": 89}
                ]
            }),
        )
        .unwrap();
        assert!(next.is_none());
        assert_eq!(openai.len(), 2);
        assert_eq!(openai[0].1.id, "gpt-old");
        assert_eq!(openai[1].0, 20);
        assert_eq!(openai[1].1.id, "ft:gpt-5:org:my-audio-helper:1");

        let (anthropic, next) = parse_models_page(
            Anthropic,
            &json!({"data": [{"id": "claude-sonnet-5-5", "display_name": "Claude Sonnet 5.5"}, {"id": "claude-haiku-5-5"}], "has_more": true, "last_id": "claude-haiku-5-5"}),
        )
        .unwrap();
        assert_eq!(next.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(anthropic[0].1.label, "Claude Sonnet 5.5");
        assert_eq!(anthropic[1].1.label, "claude-haiku-5-5");

        let (google, next) = parse_models_page(
            Google,
            &json!({
                "models": [
                    {"name": "models/gemini-3.8-flash", "displayName": "Gemini 3.8 Flash", "supportedGenerationMethods": ["generateContent"]},
                    {"name": "models/gemini-2.5-flash-preview-tts", "displayName": "Gemini TTS", "supportedGenerationMethods": ["generateContent"]},
                    {"name": "models/gemini-2.5-flash-image", "displayName": "Gemini Image", "supportedGenerationMethods": ["generateContent"]},
                    {"name": "models/gemini-2.5-flash-native-audio-latest", "displayName": "Gemini Audio", "supportedGenerationMethods": ["generateContent"]},
                    {"name": "models/gemini-no-methods", "displayName": "Missing Methods"},
                    {"name": "models/text-embedding-004", "displayName": "Embedding", "supportedGenerationMethods": ["embedContent"]}
                ],
                "nextPageToken": "page2"
            }),
        )
        .unwrap();
        assert_eq!(next.as_deref(), Some("page2"));
        assert_eq!(google.len(), 1);
        assert_eq!(google[0].1, SummaryModel { id: "gemini-3.8-flash".into(), label: "Gemini 3.8 Flash".into() });
    }

    #[test]
    fn takes_the_message_and_skips_reasoning() {
        for (provider, body) in [
            (OpenAi, json!({"output":[{"type":"reasoning"},{"type":"message","content":[{"type":"output_text","text":"Title"}]}]})),
            (Anthropic, json!({"content":[{"type":"thinking"},{"type":"text","text":"Title"}]})),
            (Google, json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"Hidden"},{"text":"Title"}]}}]})),
        ] {
            assert_eq!(extract(provider, &body), Some("Title"));
            assert_eq!(extract(provider, &json!({"error": "Rejected"})), None);
        }
    }
}
