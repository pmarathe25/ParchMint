//! Bounded model discovery using the configured provider's authenticated origin.

use std::{collections::HashSet, sync::atomic::AtomicBool, time::Instant};

use super::{AssistantError, Duration, HttpProvider, Ordering, Protocol, SecretString, Value};

const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODELS: usize = 4096;
const MAX_PAGES: usize = 32;
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);

/// Provider metadata, not a guarantee that the model supports assistant workflows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModel {
    pub id: String,
    pub display_name: String,
}

impl HttpProvider {
    /// Fetch model choices suitable for the assistant's text conversation UI.
    ///
    /// This removes known non-conversation families, not a capability probe.
    /// Compatible endpoints keep unfamiliar model names. The configured model
    /// comes first when it is listed; stable aliases precede dated snapshots.
    /// A manually configured ID is never invented as an available model.
    pub fn list_assistant_models(
        &self,
        credential: &SecretString,
        cancelled: &AtomicBool,
    ) -> Result<Vec<ProviderModel>, AssistantError> {
        let mut models = self.list_models(credential, cancelled)?;
        models.retain(|model| is_conversation_model(self.config.protocol, &model.id));
        // Plan and Anthropic catalogs already supply an intentional ordering.
        // OpenAI's general catalog includes unrelated products and snapshots.
        if self.config.protocol == Protocol::OpenAiResponses {
            models.sort_by(|left, right| {
                is_dated_snapshot(&left.id)
                    .cmp(&is_dated_snapshot(&right.id))
                    .then_with(|| openai_family_rank(&left.id).cmp(&openai_family_rank(&right.id)))
                    .then_with(|| natural_model_order(&right.id, &left.id))
            });
        } else if self.config.protocol == Protocol::OpenAiCompatible {
            models.sort_by(|left, right| natural_model_order(&left.id, &right.id));
        }
        if let Some(index) = models
            .iter()
            .position(|model| model.id == self.config.model)
        {
            let selected = models.remove(index);
            models.insert(0, selected);
        }
        Ok(models)
    }

    /// Fetch available models from this provider's validated base URL.
    ///
    /// Resolve `credential` against `self.credential_binding()` exactly as for
    /// generation. This call sends no project content and does not change the
    /// configured model. Call it off the UI thread. Cancellation is checked
    /// between bounded blocking requests; the complete operation has a 30s
    /// network deadline. Incomplete catalogs return an error, never partial data.
    pub fn list_models(
        &self,
        credential: &SecretString,
        cancelled: &AtomicBool,
    ) -> Result<Vec<ProviderModel>, AssistantError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(AssistantError::Cancelled);
        }
        if self.config.require_credential && credential.is_empty() {
            return Err(AssistantError::MissingCredential);
        }
        // Derive from the already validated endpoint; never follow URLs from
        // response bodies or attach credentials to a separately supplied URL.
        let mut endpoint = self.endpoint.clone();
        {
            let mut path = endpoint
                .path_segments_mut()
                .map_err(|_| AssistantError::InvalidConfiguration)?;
            path.pop();
            if self.config.protocol == Protocol::OpenAiCompatible {
                path.pop();
            }
            path.push("models");
        }
        let anthropic = self.config.protocol == Protocol::AnthropicMessages;
        if anthropic {
            endpoint.query_pairs_mut().append_pair("limit", "100");
        }
        let started = Instant::now();
        let mut received_bytes = 0usize;
        let mut models = Vec::new();
        let mut ids = HashSet::new();
        let mut cursors = HashSet::new();
        for _ in 0..MAX_PAGES {
            if cancelled.load(Ordering::Acquire) {
                return Err(AssistantError::Cancelled);
            }
            let remaining = CATALOG_TIMEOUT
                .checked_sub(started.elapsed())
                .filter(|remaining| !remaining.is_zero())
                .ok_or(AssistantError::Transport)?;
            let response = self.transport.get(
                &endpoint,
                self.config.protocol,
                (!credential.is_empty()).then_some(credential),
                remaining,
                MAX_CATALOG_BYTES - received_bytes,
            )?;
            if cancelled.load(Ordering::Acquire) {
                return Err(AssistantError::Cancelled);
            }
            match response.status {
                200..=299 => {}
                401 => return Err(AssistantError::Unauthorized),
                403 => return Err(AssistantError::Forbidden),
                429 => return Err(AssistantError::RateLimited),
                status => return Err(AssistantError::ServiceUnavailable(status)),
            }
            received_bytes = received_bytes
                .checked_add(response.body.len())
                .filter(|size| *size <= MAX_CATALOG_BYTES)
                .ok_or(AssistantError::ResponseTooLarge)?;
            let value: Value = serde_json::from_slice(&response.body)
                .map_err(|_| AssistantError::InvalidResponse)?;
            let plan = self.config.protocol == Protocol::ChatGptPlan;
            let data = value
                .get(if plan { "models" } else { "data" })
                .and_then(Value::as_array)
                .ok_or(AssistantError::InvalidResponse)?;
            if data.len() > MAX_MODELS {
                return Err(AssistantError::ResponseTooLarge);
            }
            for item in data {
                if plan && item.get("visibility").and_then(Value::as_str) != Some("list") {
                    continue;
                }
                let id = metadata_text(item.get(if plan { "slug" } else { "id" }))?;
                let display_name = match item.get("display_name") {
                    None | Some(Value::Null) => id,
                    value => metadata_text(value)?,
                };
                if ids.insert(id.to_owned()) {
                    if models.len() == MAX_MODELS {
                        return Err(AssistantError::ResponseTooLarge);
                    }
                    models.push(ProviderModel {
                        id: id.to_owned(),
                        display_name: display_name.to_owned(),
                    });
                }
            }
            let has_more = match value.get("has_more") {
                Some(Value::Bool(value)) => *value,
                None if !anthropic => false,
                _ => return Err(AssistantError::InvalidResponse),
            };
            if !has_more {
                return Ok(models);
            }
            // OpenAI's list API has no pagination contract. Compatible servers
            // advertising an incomplete response must not silently look complete.
            if !anthropic {
                return Err(AssistantError::UnsupportedCapability);
            }
            let cursor = metadata_text(value.get("last_id"))?;
            if data.is_empty()
                || data
                    .last()
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    != Some(cursor)
                || !cursors.insert(cursor.to_owned())
            {
                return Err(AssistantError::InvalidResponse);
            }
            endpoint.set_query(None);
            endpoint
                .query_pairs_mut()
                .append_pair("limit", "100")
                .append_pair("after_id", cursor);
        }
        Err(AssistantError::ResponseTooLarge)
    }
}

fn openai_family_rank(id: &str) -> u8 {
    if id.starts_with("gpt-") {
        0
    } else if id.starts_with('o') {
        1
    } else if id.starts_with("chatgpt-") {
        2
    } else {
        3
    }
}

fn is_conversation_model(protocol: Protocol, id: &str) -> bool {
    // These catalogs serve conversation endpoints exclusively. In particular,
    // do not infer plan capabilities from API model naming conventions.
    if matches!(
        protocol,
        Protocol::AnthropicMessages | Protocol::ChatGptPlan
    ) {
        return true;
    }
    let lower = id.to_ascii_lowercase();
    // Fine-tunes retain the capabilities of their base model.
    let base = lower
        .strip_prefix("ft:")
        .and_then(|fine_tune| fine_tune.split(':').next())
        .unwrap_or(&lower);
    let leaf = base.rsplit('/').next().unwrap_or(base);
    let non_conversation = leaf.split(['-', '_', '.', ':']).any(|part| {
        matches!(
            part,
            "embedding"
                | "embeddings"
                | "embed"
                | "rerank"
                | "reranker"
                | "moderation"
                | "audio"
                | "realtime"
                | "transcribe"
                | "transcription"
                | "whisper"
                | "tts"
        )
    }) || [
        "gpt-image",
        "chatgpt-image",
        "gpt-live",
        "dall-e",
        "sora",
        "bge-",
        "e5-",
    ]
    .iter()
    .any(|prefix| leaf.starts_with(prefix));
    if non_conversation {
        return false;
    }
    if protocol == Protocol::OpenAiCompatible {
        return true;
    }
    // The Responses adapter cannot use legacy completion-only models or the
    // specialized Chat Completions search-preview models.
    !base.contains("instruct")
        && !base.contains("search-preview")
        && (base.starts_with("gpt-")
            || base.starts_with("chatgpt-")
            || base
                .strip_prefix('o')
                .and_then(|rest| rest.chars().next())
                .is_some_and(|character| character.is_ascii_digit()))
}

fn is_dated_snapshot(id: &str) -> bool {
    // Both YYYY-MM-DD and YYYYMMDD appear in provider model identifiers.
    let parts = id.split(['-', ':']).collect::<Vec<_>>();
    parts.iter().any(|part| {
        part.len() == 8 && part.starts_with("20") && part.bytes().all(|byte| byte.is_ascii_digit())
    }) || parts.windows(3).any(|parts| {
        parts[0].len() == 4
            && parts[0].starts_with("20")
            && parts[1].len() == 2
            && parts[2].len() == 2
            && parts
                .iter()
                .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

/// Compare numeric portions by magnitude so generation 10 follows generation 9.
fn natural_model_order(left: &str, right: &str) -> std::cmp::Ordering {
    let mut left = left.as_bytes();
    let mut right = right.as_bytes();
    while let (Some(&left_byte), Some(&right_byte)) = (left.first(), right.first()) {
        if left_byte.is_ascii_digit() && right_byte.is_ascii_digit() {
            let left_len = left.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let right_len = right
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let order = left_len
                .cmp(&right_len)
                .then_with(|| left[..left_len].cmp(&right[..right_len]));
            if !order.is_eq() {
                return order;
            }
            left = &left[left_len..];
            right = &right[right_len..];
        } else {
            let order = left_byte.cmp(&right_byte);
            if !order.is_eq() {
                return order;
            }
            left = &left[1..];
            right = &right[1..];
        }
    }
    left.len().cmp(&right.len())
}

fn metadata_text(value: Option<&Value>) -> Result<&str, AssistantError> {
    value
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 256
                && value.trim() == *value
                && !value.chars().any(char::is_control)
        })
        .ok_or(AssistantError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    use super::*;
    use crate::{HttpResponse, ProviderConfig, ReqwestTransport, Transport, Url};
    use serde_json::json;

    struct CatalogTransport {
        replies: Mutex<VecDeque<HttpResponse>>,
        requests: Mutex<Vec<(String, Protocol, bool)>>,
    }

    impl CatalogTransport {
        fn new(replies: Vec<Value>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(
                    replies
                        .into_iter()
                        .map(|value| HttpResponse {
                            status: 200,
                            body: serde_json::to_vec(&value).unwrap(),
                        })
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl Transport for CatalogTransport {
        fn get(
            &self,
            url: &Url,
            protocol: Protocol,
            credential: Option<&SecretString>,
            timeout: Duration,
            max_response_bytes: usize,
        ) -> Result<HttpResponse, AssistantError> {
            assert!(timeout <= CATALOG_TIMEOUT);
            assert!(max_response_bytes <= MAX_CATALOG_BYTES);
            self.requests
                .lock()
                .unwrap()
                .push((url.to_string(), protocol, credential.is_some()));
            Ok(self.replies.lock().unwrap().pop_front().unwrap())
        }

        fn post(
            &self,
            _: &Url,
            _: Protocol,
            _: Option<&SecretString>,
            _: &[u8],
            _: Duration,
            _: usize,
        ) -> Result<HttpResponse, AssistantError> {
            panic!("model listing must not send a generation request")
        }
    }

    fn config(protocol: Protocol) -> ProviderConfig {
        ProviderConfig {
            protocol,
            base_url: "https://example.test/custom/v1/".into(),
            model: "configured-model".into(),
            ask_system_prompt: None,
            research_system_prompt: None,
            require_credential: true,
            compatible_function_tools: false,
            compatible_streaming: false,
        }
    }

    fn list(provider: &HttpProvider) -> Result<Vec<ProviderModel>, AssistantError> {
        provider.list_models(&SecretString::new("test-key"), &AtomicBool::new(false))
    }

    #[test]
    fn chatgpt_plan_catalog_uses_visible_slugs_and_display_names() {
        let transport = CatalogTransport::new(vec![json!({"models":[
            {"slug":"plan-model", "display_name":"Plan model", "visibility":"list"},
            {"slug":"hidden-model", "display_name":"Hidden", "visibility":"hidden"}
        ]})]);
        let mut profile = config(Protocol::ChatGptPlan);
        profile.base_url = "https://api.openai.com/v1".into();
        let provider = HttpProvider::new(profile, transport).unwrap();
        assert_eq!(
            list(&provider).unwrap(),
            vec![ProviderModel {
                id: "plan-model".into(),
                display_name: "Plan model".into(),
            }]
        );
    }

    #[test]
    fn openai_and_compatible_use_validated_base_and_deduplicate_without_filtering_ids() {
        for protocol in [Protocol::OpenAiResponses, Protocol::OpenAiCompatible] {
            let transport = CatalogTransport::new(vec![json!({"data": [
                {"id": "custom/model"}, {"id": "custom/model"}, {"id": "embedding-model"}
            ]})]);
            let provider = HttpProvider::new(config(protocol), transport.clone()).unwrap();
            let binding = provider.credential_binding();
            let models = list(&provider).unwrap();
            assert_eq!(models.len(), 2);
            assert_eq!(models[0].id, "custom/model");
            assert_eq!(models[0].display_name, "custom/model");
            assert_eq!(provider.credential_binding(), binding);
            assert_eq!(
                transport.requests.lock().unwrap().as_slice(),
                &[(
                    "https://example.test/custom/v1/models".into(),
                    protocol,
                    true
                )]
            );
        }
    }

    #[test]
    fn assistant_catalog_excludes_non_conversation_openai_products() {
        let ids = [
            "text-embedding-3-large",
            "gpt-image-1",
            "chatgpt-image-latest",
            "gpt-4o-mini-tts",
            "gpt-4o-transcribe",
            "gpt-realtime",
            "gpt-live-1",
            "gpt-audio",
            "whisper-1",
            "tts-1",
            "omni-moderation-latest",
            "dall-e-3",
            "sora-2",
            "babbage-002",
            "davinci-002",
            "gpt-3.5-turbo-instruct",
            "gpt-4o-search-preview",
            "computer-use-preview",
            "gpt-4.1",
            "gpt-4o-mini",
            "o3",
            "ft:gpt-4.1:my-org:custom:id",
        ];
        let transport = CatalogTransport::new(vec![json!({"data": ids
            .iter().map(|id| json!({"id": id})).collect::<Vec<_>>()})]);
        let provider = HttpProvider::new(config(Protocol::OpenAiResponses), transport).unwrap();
        let models = provider
            .list_assistant_models(&SecretString::new("test-key"), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(models.len(), 4);
        for id in &ids[18..] {
            assert!(models.iter().any(|model| model.id == *id));
        }
    }

    #[test]
    fn assistant_catalog_prioritizes_selected_model_then_aliases_and_recent_generations() {
        let ids = [
            "gpt-9-2026-01-02",
            "gpt-9",
            "gpt-10",
            "gpt-8-2025-01-01",
            "o3",
        ];
        let transport = CatalogTransport::new(vec![json!({"data": ids
            .iter().map(|id| json!({"id": id})).collect::<Vec<_>>()})]);
        let mut profile = config(Protocol::OpenAiResponses);
        profile.model = "gpt-8-2025-01-01".into();
        let provider = HttpProvider::new(profile, transport).unwrap();
        let models = provider
            .list_assistant_models(&SecretString::new("test-key"), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [
                "gpt-8-2025-01-01",
                "gpt-10",
                "gpt-9",
                "o3",
                "gpt-9-2026-01-02"
            ]
        );
    }

    #[test]
    fn compatible_catalog_preserves_custom_chat_and_vision_names() {
        let ids = [
            "my-company/writer-2",
            "my-company/vision-10",
            "my-company/vision-2",
            "Qwen/Qwen3-Embedding-8B",
            "nomic-embed-text-v1.5",
            "BAAI/bge-m3",
            "my-company/reranker-1",
        ];
        let transport = CatalogTransport::new(vec![json!({"data": ids
            .iter().map(|id| json!({"id": id})).collect::<Vec<_>>()})]);
        let provider = HttpProvider::new(config(Protocol::OpenAiCompatible), transport).unwrap();
        let models = provider
            .list_assistant_models(&SecretString::new("test-key"), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            [
                "my-company/vision-2",
                "my-company/vision-10",
                "my-company/writer-2"
            ]
        );
        // A configured ID absent from discovery is not advertised as available.
        assert!(!models.iter().any(|model| model.id == "configured-model"));
    }

    #[test]
    fn plan_catalog_preserves_provider_order_and_visibility() {
        let transport = CatalogTransport::new(vec![json!({"models": [
            {"slug": "z-recommended", "visibility": "list"},
            {"slug": "a-alternative", "visibility": "list"},
            {"slug": "hidden-model", "visibility": "hidden"}
        ]})]);
        let mut profile = config(Protocol::ChatGptPlan);
        profile.base_url = "https://api.openai.com/v1".into();
        profile.model = "hidden-model".into();
        let provider = HttpProvider::new(profile, transport).unwrap();
        let models = provider
            .list_assistant_models(&SecretString::new("test-key"), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["z-recommended", "a-alternative"]
        );
    }

    #[test]
    fn anthropic_paginates_and_encodes_cursor_on_same_endpoint() {
        let transport = CatalogTransport::new(vec![
            json!({"data": [{"id": "model/a?b", "display_name": "Model A"}], "has_more": true, "last_id": "model/a?b"}),
            json!({"data": [{"id": "model-b"}], "has_more": false}),
        ]);
        let provider =
            HttpProvider::new(config(Protocol::AnthropicMessages), transport.clone()).unwrap();
        let models = list(&provider).unwrap();
        assert_eq!(models[0].display_name, "Model A");
        assert_eq!(models[1].id, "model-b");
        let requests = transport.requests.lock().unwrap();
        assert_eq!(
            requests[0].0,
            "https://example.test/custom/v1/models?limit=100"
        );
        assert_eq!(
            requests[1].0,
            "https://example.test/custom/v1/models?limit=100&after_id=model%2Fa%3Fb"
        );
    }

    #[test]
    fn cancellation_and_missing_credentials_do_not_submit() {
        let transport = CatalogTransport::new(vec![]);
        let provider =
            HttpProvider::new(config(Protocol::OpenAiResponses), transport.clone()).unwrap();
        assert_eq!(
            provider.list_models(&SecretString::new("test-key"), &AtomicBool::new(true)),
            Err(AssistantError::Cancelled)
        );
        assert_eq!(
            provider.list_models(&SecretString::new(""), &AtomicBool::new(false)),
            Err(AssistantError::MissingCredential)
        );
        assert!(transport.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn keyless_compatible_listing_omits_credentials() {
        let transport = CatalogTransport::new(vec![json!({"data": []})]);
        let mut profile = config(Protocol::OpenAiCompatible);
        profile.require_credential = false;
        profile.base_url = "http://127.0.0.1:1234/v1".into();
        let provider = HttpProvider::new(profile, transport.clone()).unwrap();
        assert!(
            provider
                .list_models(&SecretString::new(""), &AtomicBool::new(false))
                .unwrap()
                .is_empty()
        );
        assert!(!transport.requests.lock().unwrap()[0].2);
    }

    #[test]
    fn rejects_malformed_catalogs_and_incomplete_compatible_lists() {
        for value in [
            json!({}),
            json!({"data": [{"id": ""}]}),
            json!({"data": [{"id": "a\nb"}]}),
            json!({"data": [{"id": "x".repeat(257)}]}),
        ] {
            let provider = HttpProvider::new(
                config(Protocol::OpenAiResponses),
                CatalogTransport::new(vec![value]),
            )
            .unwrap();
            assert_eq!(list(&provider), Err(AssistantError::InvalidResponse));
        }
        let provider = HttpProvider::new(
            config(Protocol::OpenAiCompatible),
            CatalogTransport::new(vec![json!({"data": [], "has_more": true})]),
        )
        .unwrap();
        assert_eq!(list(&provider), Err(AssistantError::UnsupportedCapability));
    }

    #[test]
    fn rejects_repeated_and_missing_anthropic_cursors() {
        let page = json!({"data": [{"id": "a"}], "has_more": true, "last_id": "a"});
        let provider = HttpProvider::new(
            config(Protocol::AnthropicMessages),
            CatalogTransport::new(vec![page.clone(), page]),
        )
        .unwrap();
        assert_eq!(list(&provider), Err(AssistantError::InvalidResponse));
        let provider = HttpProvider::new(
            config(Protocol::AnthropicMessages),
            CatalogTransport::new(vec![json!({"data": [], "has_more": true})]),
        )
        .unwrap();
        assert_eq!(list(&provider), Err(AssistantError::InvalidResponse));
    }

    #[test]
    fn maps_errors_without_exposing_response_bodies_and_bounds_mock_responses() {
        for (status, error) in [
            (401, AssistantError::Unauthorized),
            (403, AssistantError::Forbidden),
            (429, AssistantError::RateLimited),
            (302, AssistantError::ServiceUnavailable(302)),
        ] {
            let transport = CatalogTransport::new(vec![]);
            transport.replies.lock().unwrap().push_back(HttpResponse {
                status,
                body: b"private provider details".to_vec(),
            });
            let provider = HttpProvider::new(config(Protocol::OpenAiResponses), transport).unwrap();
            assert_eq!(list(&provider), Err(error));
        }
        let transport = CatalogTransport::new(vec![]);
        transport.replies.lock().unwrap().push_back(HttpResponse {
            status: 200,
            body: vec![b' '; MAX_CATALOG_BYTES + 1],
        });
        let provider = HttpProvider::new(config(Protocol::OpenAiResponses), transport).unwrap();
        assert_eq!(list(&provider), Err(AssistantError::ResponseTooLarge));
    }

    #[test]
    fn bounds_catalog_pages_model_count_and_aggregate_bytes() {
        let pages = (0..MAX_PAGES)
            .map(|index| {
                let id = format!("model-{index}");
                json!({"data": [{"id": id}], "has_more": true, "last_id": id})
            })
            .collect();
        let transport = CatalogTransport::new(pages);
        let provider =
            HttpProvider::new(config(Protocol::AnthropicMessages), transport.clone()).unwrap();
        assert_eq!(list(&provider), Err(AssistantError::ResponseTooLarge));
        assert_eq!(transport.requests.lock().unwrap().len(), MAX_PAGES);

        let models: Vec<_> = (0..=MAX_MODELS)
            .map(|index| json!({"id": format!("model-{index}")}))
            .collect();
        let provider = HttpProvider::new(
            config(Protocol::OpenAiResponses),
            CatalogTransport::new(vec![json!({"data": models})]),
        )
        .unwrap();
        assert_eq!(list(&provider), Err(AssistantError::ResponseTooLarge));

        let transport = CatalogTransport::new(vec![
            json!({"data": [{"id": "a"}], "has_more": true, "last_id": "a", "padding": "x".repeat(MAX_CATALOG_BYTES / 2)}),
            json!({"data": [{"id": "b"}], "has_more": false, "padding": "x".repeat(MAX_CATALOG_BYTES / 2)}),
        ]);
        let provider = HttpProvider::new(config(Protocol::AnthropicMessages), transport).unwrap();
        assert_eq!(list(&provider), Err(AssistantError::ResponseTooLarge));
    }

    #[test]
    fn reqwest_model_listing_sends_provider_auth_and_does_not_follow_redirects() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            thread,
        };
        for protocol in [
            Protocol::OpenAiResponses,
            Protocol::AnthropicMessages,
            Protocol::OpenAiCompatible,
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                let request = String::from_utf8(request).unwrap().to_lowercase();
                assert!(request.starts_with("get /v1/models"));
                if protocol == Protocol::AnthropicMessages {
                    assert!(request.contains("x-api-key: test-key\r\n"));
                    assert!(request.contains("anthropic-version: 2023-06-01\r\n"));
                    assert!(!request.contains("authorization:"));
                } else {
                    assert!(request.contains("authorization: bearer test-key\r\n"));
                    assert!(!request.contains("x-api-key:"));
                }
                stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            });
            let mut profile = config(protocol);
            profile.base_url = format!("http://{address}/v1");
            let provider =
                HttpProvider::new(profile, Arc::new(ReqwestTransport::new().unwrap())).unwrap();
            assert_eq!(
                list(&provider),
                Err(AssistantError::ServiceUnavailable(302))
            );
            server.join().unwrap();
        }
    }
}
