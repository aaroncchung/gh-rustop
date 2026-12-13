use gh_rustop_store::settings::SummaryProvider::{self, *};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};

use super::{INVALID, Reply};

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
            .json(&json!({"model":model, "messages":[{"role":"user","content":prompt}], "max_tokens":256})),
        Google => client
            .post(format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"))
            .header("x-goog-api-key", key)
            .json(&json!({"contents":[{"parts":[{"text":prompt}]}], "generationConfig":{"maxOutputTokens":1024}})),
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

pub(super) async fn generate(provider: SummaryProvider, model: &str, prompt: &str, key: &str) -> Reply {
    let client = Client::builder().redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "Couldn't start the API client.")?;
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
