//! A model on the local provider. It answers from what it knows and the
//! asks of its session. It has no tools, so it never reads the project.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_provider::{Client, ProviderError};
use aria_settings::{LocalProvider, Quote, config::AssistantId, rpc::RpcErrorCode};
use serde_json::{Value, json};

use super::prompt_run::PromptAnswer;
use super::{
    Assistant, AssistantError, AssistantKind, AssistantModel, AssistantStatus, ModelGroup,
    ModelServer, ModelSource, PromptRun, Session, SessionSpec, SignInError, SignInMethod,
    SignInProgress, StepSink, quoted,
};

pub(super) const KIND: AssistantKind = AssistantKind::ModelServer(ModelServer {
    setup_url: "https://docs.ariavoice.dev/user-guide/chat.html#use-a-local-model",
});

/// How long a readiness check or a model list may take.
const LIST_BUDGET: Duration = Duration::from_secs(3);
/// Far more than any reply. Counts the event stream's bytes, not just the reply.
const MAX_STREAM_BYTES: usize = 4 * 1024 * 1024;
const NO_ENDPOINT: &str =
    "run `aria settings set provider.endpoint http://127.0.0.1:PORT/v1/chat/completions`";
const NO_MODEL: &str =
    "add local-model = \"MODEL_ID\" under [assistant.models] in the settings file";
/// The default ports of common model servers, in the order they are offered:
/// Ollama, LM Studio, vLLM, then llama-server's older and current defaults.
const COMMON_PORTS: [NonZeroU16; 5] = [
    NonZeroU16::new(11434).unwrap(),
    NonZeroU16::new(1234).unwrap(),
    NonZeroU16::new(8000).unwrap(),
    NonZeroU16::new(8080).unwrap(),
    NonZeroU16::new(9931).unwrap(),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundModelServer {
    pub provider: LocalProvider,
    pub model_count: usize,
}

/// Returns answering local servers in preference order. Sends only model-list
/// requests.
pub fn find_model_servers(cancel: &CancelToken) -> Result<Vec<FoundModelServer>, AssistantError> {
    find_model_servers_with(&COMMON_PORTS, cancel)
}

fn find_model_servers_with(
    ports: &[NonZeroU16],
    cancel: &CancelToken,
) -> Result<Vec<FoundModelServer>, AssistantError> {
    Ok(probe_servers(ports, None, cancel)?
        .into_iter()
        .filter_map(|(provider, result)| {
            Some(FoundModelServer {
                provider,
                model_count: result.ok()?.len(),
            })
        })
        .collect())
}

type ServerListing = (LocalProvider, Result<Vec<String>, ProviderError>);

fn probe_servers(
    ports: &[NonZeroU16],
    configured: Option<&LocalProvider>,
    cancel: &CancelToken,
) -> Result<Vec<ServerListing>, AssistantError> {
    if cancel.is_cancelled() {
        return Err(AssistantError::Cancelled);
    }
    let deadline = Instant::now() + LIST_BUDGET;
    let found = std::thread::scope(|scope| {
        let common = ports
            .iter()
            .map(|&port| LocalProvider::loopback(port))
            .filter(|server| Some(server) != configured);
        let probes: Vec<_> = configured
            .cloned()
            .into_iter()
            .chain(common)
            .map(|provider| {
                scope.spawn(move || {
                    let result = provider.client().models(deadline, cancel);
                    (provider, result)
                })
            })
            .collect();
        probes
            .into_iter()
            .map(|probe| {
                probe
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    if cancel.is_cancelled() {
        return Err(AssistantError::Cancelled);
    }
    Ok(found)
}

fn local_models(ids: Vec<String>) -> Vec<AssistantModel> {
    let mut seen = std::collections::HashSet::new();
    ids.iter()
        .filter(|id| {
            !id.is_empty() && aria_settings::is_valid_model_id(id) && seen.insert(id.as_str())
        })
        .map(|id| AssistantModel {
            name: id.clone(),
            id: id.clone(),
        })
        .collect()
}

fn readiness(
    endpoint: &str,
    model: Option<&str>,
    listing: Result<&[String], ProviderError>,
) -> (AssistantStatus, Option<(String, String)>) {
    let status = match (model, listing) {
        (_, Err(error)) if error.is_unreachable() => AssistantStatus::Unreachable {
            endpoint: endpoint.to_owned(),
        },
        (None, _) => AssistantStatus::ModelUnset { fix: NO_MODEL },
        (Some(_), Err(error)) => AssistantStatus::Unchecked(AssistantError::Provider(error)),
        (Some(model), Ok(ids)) => match Client::listed_model(ids, model) {
            Some(listed) => {
                let alias = (listed != model && aria_settings::is_valid_model_id(listed))
                    .then(|| (model.to_owned(), listed.to_owned()));
                return (AssistantStatus::Ready, alias);
            }
            None => AssistantStatus::ModelMissing {
                model: model.to_owned(),
            },
        },
    };
    (status, None)
}

pub fn local_model_group(
    configured: Option<&LocalProvider>,
    model: Option<&str>,
    cancel: &CancelToken,
) -> Result<ModelGroup, AssistantError> {
    let listings = probe_servers(&COMMON_PORTS, configured, cancel)?;
    Ok(local_group(configured, model, listings))
}

fn local_group(
    configured: Option<&LocalProvider>,
    model: Option<&str>,
    listings: Vec<ServerListing>,
) -> ModelGroup {
    let mut status = AssistantStatus::NotConfigured { fix: NO_ENDPOINT };
    let mut sources = Vec::new();
    for (provider, result) in listings {
        let mut saved_alias = None;
        if Some(&provider) == configured {
            (status, saved_alias) = readiness(
                provider.endpoint(),
                model,
                result.as_deref().map_err(|e| *e),
            );
        } else if result.is_err() {
            continue;
        }
        sources.push(ModelSource {
            server: Some(provider),
            models: result.map(local_models).map_err(|error| match error {
                ProviderError::Timeout => RpcErrorCode::AssistantTimeout,
                ProviderError::Transport => RpcErrorCode::AssistantUnavailable,
                _ => RpcErrorCode::AssistantFailed,
            }),
            saved_alias,
        });
    }
    ModelGroup {
        assistant_id: AssistantId::LocalModel,
        status,
        sources,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub request: String,
    pub reply: String,
}

/// What an assistant session said before: its recent asks, oldest first, and
/// the quote it started from. The quote leads them even when the ask that
/// carried it no longer fits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recalled {
    pub quote: Option<Quote>,
    pub asks: Vec<Ask>,
}

pub trait SessionHistory: Send + Sync {
    fn recall(&self, resume: &str) -> Recalled;
}

pub struct LocalAssistant<H> {
    client: Option<Client>,
    model: Option<String>,
    history: H,
}

impl<H: SessionHistory> LocalAssistant<H> {
    /// `model` is the one `[assistant.models] local-model` names.
    pub fn new(provider: Option<&LocalProvider>, model: Option<String>, history: H) -> Self {
        Self {
            client: provider.map(LocalProvider::client),
            model,
            history,
        }
    }

    fn client(&self) -> Result<&Client, AssistantError> {
        self.client
            .as_ref()
            .ok_or(AssistantError::NotConfigured { fix: NO_ENDPOINT })
    }
}

impl<H: SessionHistory> Assistant for LocalAssistant<H> {
    type Session = LocalSession;

    fn sign_in(
        &self,
        _method: SignInMethod,
        _cancel: &CancelToken,
        _progress: &mut dyn FnMut(SignInProgress),
    ) -> Result<(), SignInError> {
        Err(SignInError::Unsupported)
    }

    fn models(&self, cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
        let ids = self
            .client()?
            .models(Instant::now() + LIST_BUDGET, cancel)
            .map_err(|error| provider_error(error, LIST_BUDGET))?;
        Ok(local_models(ids))
    }

    fn check_ready(&self, cancel: &CancelToken) -> AssistantStatus {
        let Some(client) = &self.client else {
            return AssistantStatus::NotConfigured { fix: NO_ENDPOINT };
        };
        let listing = client.models(Instant::now() + LIST_BUDGET, cancel);
        readiness(
            client.endpoint(),
            self.model.as_deref(),
            listing.as_deref().map_err(|e| *e),
        )
        .0
    }

    fn open(&self, spec: SessionSpec<'_>) -> LocalSession {
        let Recalled { quote, asks } = spec
            .resume
            .map(|resume| self.history.recall(resume))
            .unwrap_or_default();
        LocalSession {
            client: self.client.clone(),
            model: spec
                .model_id
                .map(str::to_owned)
                .or_else(|| self.model.clone()),
            quote,
            earlier: asks,
            resume: spec.resume.map(str::to_owned),
        }
    }

    fn run_prompt(
        &self,
        request: &PromptRun<'_>,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<PromptAnswer, AssistantError> {
        let model = request
            .model_id
            .or(self.model.as_deref())
            .ok_or(AssistantError::ModelUnset { fix: NO_MODEL })?;
        let prompt = format!(
            "{}\nAnswer with one JSON object that matches this schema: {}",
            request.prompt(),
            request.shape.schema()
        );
        let mut body = completion(model, vec![message("user", &prompt)]);
        body["response_format"] = json!({ "type": "json_object" });
        let content = stream(self.client()?, &body, cancel, timeout)?;
        let answer = serde_json::from_str(&content)
            .map_err(|_| AssistantError::Malformed("the answer is not JSON".to_owned()))?;
        request.shape.read(answer)
    }
}

/// One assistant session with the local model. The model keeps nothing
/// between requests, so each one carries the session's recent asks.
pub struct LocalSession {
    client: Option<Client>,
    model: Option<String>,
    quote: Option<Quote>,
    earlier: Vec<Ask>,
    /// `None` until the first reply of a new session.
    resume: Option<String>,
}

impl Session for LocalSession {
    fn prompt(
        &mut self,
        text: &str,
        _steps: &mut dyn StepSink,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<String, AssistantError> {
        let client = self
            .client
            .as_ref()
            .ok_or(AssistantError::NotConfigured { fix: NO_ENDPOINT })?;
        let model = self
            .model
            .as_deref()
            .ok_or(AssistantError::ModelUnset { fix: NO_MODEL })?;
        let mut messages = Vec::with_capacity(self.earlier.len() * 2 + 1);
        let mut quote = self.quote.as_ref();
        for ask in &self.earlier {
            messages.push(message("user", &quoted(quote.take(), &ask.request)));
            messages.push(message("assistant", &ask.reply));
        }
        messages.push(message("user", &quoted(quote, text)));
        let reply = stream(client, &completion(model, messages), cancel, timeout)?;
        if reply.trim().is_empty() {
            return Err(AssistantError::Malformed("the reply is empty".to_owned()));
        }
        if self.resume.is_none() {
            self.resume = Some(new_resume_id()?);
        }
        self.earlier.push(Ask {
            request: text.to_owned(),
            reply: reply.clone(),
        });
        Ok(reply)
    }

    fn resume_id(&self) -> Option<&str> {
        self.resume.as_deref()
    }
}

fn completion(model: &str, messages: Vec<Value>) -> Value {
    json!({ "model": model, "messages": messages, "stream": true })
}

fn message(role: &str, content: &str) -> Value {
    json!({ "role": role, "content": content })
}

fn stream(
    client: &Client,
    body: &Value,
    cancel: &CancelToken,
    timeout: Duration,
) -> Result<String, AssistantError> {
    client
        .stream(body, MAX_STREAM_BYTES, Instant::now() + timeout, cancel)
        .map_err(|error| provider_error(error, timeout))
}

fn provider_error(error: ProviderError, budget: Duration) -> AssistantError {
    match error {
        ProviderError::Cancelled => AssistantError::Cancelled,
        ProviderError::Timeout => AssistantError::Timeout(budget),
        error => AssistantError::Provider(error),
    }
}

/// A session's resume ID: random, so it names nothing about what was said.
fn new_resume_id() -> Result<String, AssistantError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| AssistantError::Failed(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::mpsc;

    use aria_settings::PromptKind;

    use super::*;
    use crate::chat::{AnswerShape, Step};

    /// Answers each connection with `respond(path, body)`, and sends every
    /// request body it read to the returned receiver.
    fn serve(
        respond: impl Fn(&str, &Value) -> String + Send + 'static,
    ) -> (LocalProvider, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sent, received) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let path = request_line.split_whitespace().nth(1).unwrap().to_owned();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let reply = respond(&path, &body);
                let _ = sent.send(body);
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let provider =
            LocalProvider::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        (provider, received)
    }

    fn json_reply(body: &Value) -> String {
        let body = body.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn streamed(content: &str) -> String {
        let chunk = json!({
            "choices": [{ "delta": { "role": "assistant", "content": content }, "finish_reason": "stop" }]
        });
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn listing(ids: &[&str]) -> String {
        let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
        json_reply(&json!({ "object": "list", "data": data }))
    }

    struct IgnoredSteps;

    impl StepSink for IgnoredSteps {
        fn step(&mut self, _step: Step) {}
    }

    struct ScriptedHistory {
        resume: &'static str,
        quote: Option<Quote>,
        asks: Vec<Ask>,
    }

    impl ScriptedHistory {
        fn empty() -> Self {
            Self {
                resume: "",
                quote: None,
                asks: Vec::new(),
            }
        }
    }

    impl SessionHistory for ScriptedHistory {
        fn recall(&self, resume: &str) -> Recalled {
            if resume == self.resume {
                Recalled {
                    quote: self.quote.clone(),
                    asks: self.asks.clone(),
                }
            } else {
                Recalled::default()
            }
        }
    }

    fn ask(session: &mut LocalSession, text: &str) -> Result<String, AssistantError> {
        session.prompt(
            text,
            &mut IgnoredSteps,
            &CancelToken::never(),
            Duration::from_secs(5),
        )
    }

    fn spec<'a>(resume: Option<&'a str>) -> SessionSpec<'a> {
        SessionSpec {
            workdir: Path::new("/"),
            model_id: None,
            resume,
            skill: None,
        }
    }

    #[test]
    fn a_resumed_session_sends_its_earlier_asks_before_the_request() {
        let (provider, requests) = serve(|_path, _body| streamed("Tuesday."));
        let history = ScriptedHistory {
            resume: "c1",
            quote: None,
            asks: vec![Ask {
                request: "When is the review?".to_owned(),
                reply: "Monday.".to_owned(),
            }],
        };
        let local = LocalAssistant::new(Some(&provider), Some("qwen".to_owned()), history);

        let mut session = local.open(spec(Some("c1")));
        assert_eq!(ask(&mut session, "And the launch?").unwrap(), "Tuesday.");

        let request = requests.recv().unwrap();
        assert_eq!(request["model"], "qwen");
        assert_eq!(request["stream"], true);
        assert!(request.get("tools").is_none());
        assert_eq!(
            request["messages"],
            json!([
                { "role": "user", "content": "When is the review?" },
                { "role": "assistant", "content": "Monday." },
                { "role": "user", "content": "And the launch?" }
            ])
        );
        assert_eq!(session.resume_id(), Some("c1"));
    }

    #[test]
    fn a_resumed_session_puts_its_quote_ahead_of_its_earliest_ask_or_the_request() {
        let notes = Quote::new("Launch notes".to_owned()).unwrap();
        for (asks, expected) in [
            (
                vec![Ask {
                    request: "Shorter?".to_owned(),
                    reply: "Done.".to_owned(),
                }],
                json!([
                    { "role": "user", "content": "<quote>\nLaunch notes\n</quote>\n\nShorter?" },
                    { "role": "assistant", "content": "Done." },
                    { "role": "user", "content": "And the date?" }
                ]),
            ),
            (
                Vec::new(),
                json!([
                    { "role": "user", "content": "<quote>\nLaunch notes\n</quote>\n\nAnd the date?" }
                ]),
            ),
        ] {
            let (provider, requests) = serve(|_path, _body| streamed("Friday."));
            let history = ScriptedHistory {
                resume: "c1",
                quote: Some(notes.clone()),
                asks,
            };
            let local = LocalAssistant::new(Some(&provider), Some("qwen".to_owned()), history);

            let mut session = local.open(spec(Some("c1")));
            ask(&mut session, "And the date?").unwrap();

            assert_eq!(requests.recv().unwrap()["messages"], expected);
        }
    }

    #[test]
    fn a_new_session_gets_a_resume_id_only_once_it_replies() {
        let (provider, _requests) = serve(|_path, _body| streamed("Hi."));
        let local = LocalAssistant::new(
            Some(&provider),
            Some("qwen".to_owned()),
            ScriptedHistory::empty(),
        );

        let mut session = local.open(spec(None));
        assert_eq!(session.resume_id(), None);
        ask(&mut session, "Hello").unwrap();

        let id = session.resume_id().expect("an id after the reply");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn a_prompt_run_asks_for_json_and_returns_its_text() {
        let (provider, requests) = serve(|_path, _body| streamed(r#"{"text":"Polished."}"#));
        let local = LocalAssistant::new(
            Some(&provider),
            Some("qwen".to_owned()),
            ScriptedHistory::empty(),
        );
        let run = PromptRun {
            model_id: None,
            kind: PromptKind::Rewrite,
            instructions: "Polish it.",
            transcript: "polish this",
            shape: AnswerShape::Text,
        };

        let answer = local
            .run_prompt(&run, &CancelToken::never(), Duration::from_secs(5))
            .unwrap();

        assert_eq!(answer.text, "Polished.");
        let request = requests.recv().unwrap();
        assert_eq!(request["response_format"]["type"], "json_object");
        assert_eq!(request["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_note_asks_the_local_model_for_a_title_and_reads_it() {
        let (provider, requests) =
            serve(|_path, _body| streamed(r#"{"text":"Ship it.","title":"Friday release"}"#));
        let local = LocalAssistant::new(
            Some(&provider),
            Some("qwen".to_owned()),
            ScriptedHistory::empty(),
        );
        let run = PromptRun {
            model_id: None,
            kind: PromptKind::Compose,
            instructions: "Write a note.",
            transcript: "ship it on friday",
            shape: AnswerShape::TitledText,
        };

        let answer = local
            .run_prompt(&run, &CancelToken::never(), Duration::from_secs(5))
            .unwrap();

        assert_eq!(answer.title.as_deref(), Some("Friday release"));
        let request = requests.recv().unwrap();
        let asked = request["messages"][0]["content"].as_str().unwrap();
        assert!(asked.ends_with(AnswerShape::TitledText.schema()), "{asked}");
    }

    #[test]
    fn readiness_says_what_is_missing() {
        let (provider, _requests) = serve(|path, _body| {
            assert_eq!(path, "/v1/models");
            listing(&["qwen:latest"])
        });
        let status = |provider: Option<&LocalProvider>, model: Option<&str>| {
            LocalAssistant::new(provider, model.map(str::to_owned), ScriptedHistory::empty())
                .check_ready(&CancelToken::never())
        };

        assert!(matches!(
            status(None, Some("qwen")),
            AssistantStatus::NotConfigured { fix: NO_ENDPOINT }
        ));
        assert!(matches!(
            status(Some(&provider), None),
            AssistantStatus::ModelUnset { fix: NO_MODEL }
        ));
        assert!(matches!(
            status(Some(&provider), Some("qwen")),
            AssistantStatus::Ready
        ));
        assert!(matches!(
            status(Some(&provider), Some("llama")),
            AssistantStatus::ModelMissing { model } if model == "llama"
        ));
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let dead = LocalProvider::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        assert!(matches!(
            status(Some(&dead), Some("qwen")),
            AssistantStatus::Unreachable { .. }
        ));
        assert!(matches!(
            status(Some(&dead), None),
            AssistantStatus::Unreachable { .. }
        ));
    }

    #[test]
    fn a_server_that_answers_with_an_error_still_needs_a_model() {
        let (provider, _requests) = serve(|_path, _body| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let local = LocalAssistant::new(Some(&provider), None, ScriptedHistory::empty());

        assert!(matches!(
            local.check_ready(&CancelToken::never()),
            AssistantStatus::ModelUnset { fix: NO_MODEL }
        ));
    }

    #[test]
    fn an_ask_to_a_server_that_is_gone_fails_as_unavailable() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let dead = LocalProvider::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        let local = LocalAssistant::new(
            Some(&dead),
            Some("qwen".to_owned()),
            ScriptedHistory::empty(),
        );

        let error = ask(&mut local.open(spec(None)), "Hello").unwrap_err();

        assert!(matches!(
            error,
            AssistantError::Provider(ProviderError::Transport)
        ));
    }

    fn port_of(provider: &LocalProvider) -> NonZeroU16 {
        let address = provider
            .endpoint()
            .strip_prefix("http://127.0.0.1:")
            .unwrap();
        address.split('/').next().unwrap().parse().unwrap()
    }

    #[test]
    fn catalog_keeps_server_identity_and_matches_aliases_only_on_the_configured_server() {
        let (first, _) = serve(|_, _| listing(&["qwen:latest", "qwen:latest", "--bad"]));
        let (second, _) = serve(|_, _| listing(&["qwen:latest"]));
        let ports = [port_of(&second), port_of(&first)];
        for common in [&ports[..], &ports[..1]] {
            let listings = probe_servers(common, Some(&first), &CancelToken::never()).unwrap();
            let group = local_group(Some(&first), Some("qwen"), listings);
            assert!(matches!(group.status, AssistantStatus::Ready));
            assert_eq!(group.sources.len(), 2);
            for (source, server) in group.sources.iter().zip([&first, &second]) {
                assert_eq!(source.server.as_ref(), Some(server));
                let models = source.models.as_ref().unwrap();
                assert_eq!(models.len(), 1);
                assert_eq!(models[0].id, "qwen:latest");
            }
            assert_eq!(
                group.sources[0].saved_alias,
                Some(("qwen".into(), "qwen:latest".into()))
            );
            assert_eq!(group.sources[1].saved_alias, None);
        }
    }

    #[test]
    fn only_the_configured_servers_failure_survives_discovery() {
        let server = |port| LocalProvider::loopback(NonZeroU16::new(port).unwrap());
        let group = local_group(
            Some(&server(1234)),
            None,
            vec![
                (server(1234), Err(ProviderError::Transport)),
                (server(8080), Err(ProviderError::Timeout)),
                (server(11434), Ok(vec![])),
            ],
        );
        assert!(matches!(group.status, AssistantStatus::Unreachable { .. }));
        assert_eq!(group.sources.len(), 2);
        assert_eq!(
            group.sources[0].models,
            Err(RpcErrorCode::AssistantUnavailable)
        );
        assert_eq!(group.sources[1].models, Ok(vec![]));
    }

    #[test]
    fn finding_servers_keeps_the_ones_that_list_models_in_port_order() {
        let (two, _) = serve(|_path, _body| listing(&["qwen", "llama"]));
        let (none_yet, _) = serve(|_path, _body| json_reply(&json!({ "data": null })));
        let (failing, _) = serve(|_path, _body| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let (garbled, _) = serve(|_path, _body| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_owned()
        });
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = NonZeroU16::new(closed.local_addr().unwrap().port()).unwrap();
        drop(closed);
        let ports = [
            port_of(&failing),
            port_of(&two),
            closed_port,
            port_of(&garbled),
            port_of(&none_yet),
        ];

        let found = find_model_servers_with(&ports, &CancelToken::never()).unwrap();

        assert_eq!(
            found,
            [
                FoundModelServer {
                    provider: two,
                    model_count: 2
                },
                FoundModelServer {
                    provider: none_yet,
                    model_count: 0
                },
            ]
        );
    }

    #[test]
    fn finding_servers_ends_within_its_budget_when_a_port_never_answers() {
        // Connections queue in the backlog, and nothing ever answers them.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();

        let found = find_model_servers_with(
            &[NonZeroU16::new(silent.local_addr().unwrap().port()).unwrap()],
            &CancelToken::never(),
        )
        .unwrap();

        assert!(found.is_empty());
        assert!(started.elapsed() < LIST_BUDGET + Duration::from_secs(1));
    }
}
