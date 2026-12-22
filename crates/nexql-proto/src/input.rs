// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Asking the person something without a server-to-client request
//! (multi round-trip requests, MCP 2026-07-28).
//!
//! The server answers "input required" with the question and a
//! `requestState`. The client asks the person and sends the request again with
//! the answer and that state. The state is signed with a key that lives as
//! long as the process, and names the caller, the request with all its
//! arguments, and the exact question. An answer therefore counts once, for the
//! request and question it was given for, until it expires.
//!
//! Nothing secret goes into the state: it is signed, not encrypted.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::ProtoError;
use crate::handler::APPROVAL_TIMEOUT;

/// The key of the one question a result asks.
const QUESTION: &str = "approval";
const MAX_STATE_BYTES: usize = 64 * 1024;
/// Keep the two uses of the key apart.
const STATE_LABEL: &str = "nexql-proto/request-state/v1";
const REQUEST_LABEL: &str = "nexql-proto/request/v1";

type HmacSha256 = Hmac<Sha256>;

/// What one request can ask its client. Clones share the same request.
#[derive(Clone)]
pub struct InputExchange(Arc<Exchange>);

struct Exchange {
    can_ask: bool,
    /// Answers the client brought back, by the digest of their question.
    answers: BTreeMap<String, Value>,
    outcome: Mutex<Outcome>,
}

#[derive(Default)]
pub(crate) enum Outcome {
    #[default]
    Finished,
    Asked(Question),
    /// Only a prompt could have let the request go on, and the client did not
    /// say it can show one.
    NeedsPrompt(String),
}

pub(crate) struct Question {
    message: String,
    schema: Value,
    digest: String,
}

impl InputExchange {
    pub(crate) fn new(can_ask: bool, answers: BTreeMap<String, Value>) -> Self {
        Self(Arc::new(Exchange {
            can_ask,
            answers,
            outcome: Mutex::default(),
        }))
    }

    /// Whether the client said it can show a form.
    pub fn can_ask(&self) -> bool {
        self.0.can_ask
    }

    /// The client's answer (an `ElicitResult`) to exactly this question.
    /// `None` when it has not been asked yet: the request then has to stop
    /// without doing anything, and its result is replaced by the question.
    ///
    /// `about` is what the answer is good for besides the text shown, for
    /// example the server a statement would run on. An answer does not carry
    /// over to another `about`. It must not hold secrets: the client gets a
    /// digest of it.
    pub fn ask(&self, message: &str, schema: Value, about: &str) -> Option<Value> {
        let digest = digest(&[message, &canonical(&schema), about]);
        if let Some(answer) = self.0.answers.get(&digest) {
            return Some(answer.clone());
        }
        *self.outcome() = Outcome::Asked(Question {
            message: message.to_owned(),
            schema,
            digest,
        });
        None
    }

    /// Say that the request failed only because the client shows no prompts.
    pub fn needs_prompt(&self, message: &str) {
        *self.outcome() = Outcome::NeedsPrompt(message.to_owned());
    }

    pub(crate) fn take_outcome(&self) -> Outcome {
        std::mem::take(&mut *self.outcome())
    }

    pub(crate) fn answers(&self) -> &BTreeMap<String, Value> {
        &self.0.answers
    }

    fn outcome(&self) -> MutexGuard<'_, Outcome> {
        self.0.outcome.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a `requestState` says. The names are short because the client stores
/// and returns it.
#[derive(Serialize, Deserialize)]
struct State {
    /// Unique per state; spent when an answer is accepted.
    n: String,
    /// Expiry, in milliseconds of the signer's clock.
    e: u64,
    /// The caller and the request: a keyed digest, because who holds a state
    /// could otherwise test guesses at the caller's token.
    r: String,
    /// Digest of the question asked.
    q: String,
    /// Answers accepted in earlier rounds of the same request.
    #[serde(default)]
    a: BTreeMap<String, Value>,
}

/// Signs, checks and spends `requestState` values.
///
/// Key, clock and the list of spent states share one process: a restart
/// forgets all three, so no state outlives the list that says it was used.
pub(crate) struct RequestStates {
    key: [u8; 32],
    started: Instant,
    ttl: Duration,
    /// Spent states and when they would have expired.
    spent: Mutex<HashMap<String, u64>>,
}

impl RequestStates {
    pub(crate) fn new() -> Result<Self, ProtoError> {
        Self::with_ttl(APPROVAL_TIMEOUT)
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Result<Self, ProtoError> {
        let mut key = [0; 32];
        getrandom::fill(&mut key)
            .map_err(|e| ProtoError::Other(format!("no random numbers for a signing key: {e}")))?;
        Ok(Self {
            key,
            started: Instant::now(),
            ttl,
            spent: Mutex::default(),
        })
    }

    /// The result that asks `question`, for the request with digest `request`.
    pub(crate) fn input_required(
        &self,
        request: &str,
        question: Question,
        answers: &BTreeMap<String, Value>,
    ) -> Value {
        let state = self.seal(&State {
            n: uuid::Uuid::new_v4().to_string(),
            e: self.now() + self.ttl.as_millis() as u64,
            r: self.tag(REQUEST_LABEL, request),
            q: question.digest,
            a: answers.clone(),
        });
        json!({
            "resultType": "input_required",
            "inputRequests": {
                QUESTION: {
                    "method": "elicitation/create",
                    "params": {
                        "mode": "form",
                        "message": question.message,
                        "requestedSchema": question.schema,
                    }
                }
            },
            "requestState": state,
        })
    }

    /// The answers that come with a request: none without a `requestState`.
    /// A state that is not for this very request is an error. One that is,
    /// with an answer, is spent here, before anything runs.
    pub(crate) fn answers(
        &self,
        request: &str,
        params: &Value,
    ) -> Result<BTreeMap<String, Value>, &'static str> {
        let Some(sealed) = params.get("requestState") else {
            // Answers without a state answer nothing we asked.
            return Ok(BTreeMap::new());
        };
        let state = sealed.as_str().and_then(|s| self.unseal(s)).ok_or(
            "requestState is not valid for this server. Send the request again without it",
        )?;
        if state.e <= self.now() {
            return Err("requestState has expired. Send the request again without it");
        }
        if state.r != self.tag(REQUEST_LABEL, request) {
            return Err(
                "requestState belongs to another request. Send this request again without it",
            );
        }
        let answer = params
            .get("inputResponses")
            .and_then(|r| r.get(QUESTION))
            .filter(|a| a.get("action").is_some_and(Value::is_string));
        // Without an answer, start over. The earlier answers are dropped too:
        // the state is not spent, so they could otherwise count twice.
        let Some(answer) = answer else {
            return Ok(BTreeMap::new());
        };
        if !self.spend(state.n, state.e) {
            return Err("requestState was already used. Send the request again without it");
        }
        let mut answers = state.a;
        answers.insert(state.q, answer.clone());
        Ok(answers)
    }

    /// `false` when it was spent before.
    fn spend(&self, nonce: String, expires: u64) -> bool {
        let now = self.now();
        let mut spent = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        spent.retain(|_, expires| *expires > now);
        spent.insert(nonce, expires).is_none()
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn mac(&self, label: &str, text: &str) -> HmacSha256 {
        let mut mac =
            HmacSha256::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(label.as_bytes());
        mac.update(&[0]);
        mac.update(text.as_bytes());
        mac
    }

    fn tag(&self, label: &str, text: &str) -> String {
        URL_SAFE_NO_PAD.encode(self.mac(label, text).finalize().into_bytes())
    }

    fn seal(&self, state: &State) -> String {
        let json = serde_json::to_vec(state).expect("a state is plain JSON");
        let body = URL_SAFE_NO_PAD.encode(json);
        let tag = self.tag(STATE_LABEL, &body);
        format!("{body}.{tag}")
    }

    fn unseal(&self, sealed: &str) -> Option<State> {
        if sealed.len() > MAX_STATE_BYTES {
            return None;
        }
        let (body, tag) = sealed.split_once('.')?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        // Compares in constant time.
        self.mac(STATE_LABEL, body).verify_slice(&tag).ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
    }
}

/// Names one caller's request: the method and every parameter except the ones
/// that change between rounds.
pub(crate) fn request_digest(principal: &str, method: &str, params: &Value) -> String {
    let mut params = params.clone();
    if let Some(map) = params.as_object_mut() {
        for key in ["_meta", "inputResponses", "requestState"] {
            map.remove(key);
        }
    }
    digest(&[principal, method, &canonical(&params)])
}

/// A digest of the parts and of where each one ends.
fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

/// JSON text that does not depend on the order of object keys.
fn canonical(value: &Value) -> String {
    fn ordered(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by_key(|(key, _)| *key);
                let entries = entries.into_iter().map(|(k, v)| (k.clone(), ordered(v)));
                Value::Object(entries.collect::<Map<_, _>>())
            }
            Value::Array(items) => Value::Array(items.iter().map(ordered).collect()),
            other => other.clone(),
        }
    }
    ordered(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(sql: &str) -> Value {
        json!({"name": "execute_sql", "arguments": {"sql": sql, "dry_run": false}})
    }

    fn yes() -> Value {
        json!({"action": "accept", "content": {"confirm": true}})
    }

    /// Ask "Run it?" about `params` and return the state the client gets.
    fn asked(states: &RequestStates, principal: &str, params: &Value) -> String {
        let request = request_digest(principal, "tools/call", params);
        let input = InputExchange::new(true, states.answers(&request, params).unwrap());
        assert_eq!(input.ask("Run it?", json!({}), "db1"), None);
        let Outcome::Asked(question) = input.take_outcome() else {
            panic!("no question");
        };
        let result = states.input_required(&request, question, input.answers());
        result["requestState"].as_str().unwrap().to_owned()
    }

    fn retry(params: &Value, state: &str, answer: Value) -> Value {
        let mut params = params.clone();
        params["requestState"] = json!(state);
        params["inputResponses"] = json!({ QUESTION: answer });
        params
    }

    fn open(
        states: &RequestStates,
        principal: &str,
        params: &Value,
    ) -> Result<InputExchange, &'static str> {
        let request = request_digest(principal, "tools/call", params);
        let answers = states.answers(&request, params)?;
        Ok(InputExchange::new(true, answers))
    }

    #[test]
    fn an_answer_counts_once() {
        let states = RequestStates::new().unwrap();
        let call = params("DELETE FROM t");
        let again = retry(&call, &asked(&states, "me", &call), yes());
        let input = open(&states, "me", &again).unwrap();
        assert_eq!(input.ask("Run it?", json!({}), "db1"), Some(yes()));
        let used = open(&states, "me", &again).err().unwrap();
        assert!(used.contains("already used"), "{used}");
    }

    #[test]
    fn an_answer_is_for_one_question_and_target() {
        let states = RequestStates::new().unwrap();
        let call = params("DELETE FROM t");
        for (message, schema, about) in [
            ("Run it twice?", json!({}), "db1"),
            ("Run it?", json!({"type": "object"}), "db1"),
            ("Run it?", json!({}), "db2"),
        ] {
            let again = retry(&call, &asked(&states, "me", &call), yes());
            let input = open(&states, "me", &again).unwrap();
            assert_eq!(input.ask(message, schema, about), None);
        }
    }

    #[test]
    fn a_state_is_for_one_request_and_caller() {
        let states = RequestStates::new().unwrap();
        let call = params("DELETE FROM t WHERE id = 1");
        let state = asked(&states, "me", &call);
        for (principal, other) in [
            ("me", params("DELETE FROM t")),
            ("someone else", call.clone()),
            (
                "me",
                json!({"name": "apply_ddl", "arguments": call["arguments"]}),
            ),
        ] {
            let refused = open(&states, principal, &retry(&other, &state, yes()));
            assert!(refused.err().unwrap().contains("another request"));
        }
        // Being refused elsewhere did not spend it, and key order is not a change.
        let reordered = json!({"arguments": {"dry_run": false, "sql": call["arguments"]["sql"]},
            "name": "execute_sql", "_meta": {"progressToken": 7}});
        assert!(open(&states, "me", &retry(&reordered, &state, yes())).is_ok());
    }

    #[test]
    fn an_expired_state_is_refused() {
        let states = RequestStates::with_ttl(Duration::from_millis(30)).unwrap();
        let call = params("DELETE FROM t");
        let state = asked(&states, "me", &call);
        std::thread::sleep(Duration::from_millis(40));
        let expired = open(&states, "me", &retry(&call, &state, yes()));
        assert!(expired.err().unwrap().contains("expired"));
    }

    #[test]
    fn a_state_from_elsewhere_or_changed_is_refused() {
        let (states, other) = (RequestStates::new().unwrap(), RequestStates::new().unwrap());
        let call = params("DELETE FROM t");
        let foreign = asked(&other, "me", &call);
        let own = asked(&states, "me", &call);
        let (body, tag) = own.split_once('.').unwrap();
        let mut state: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
        state["e"] = json!(u64::MAX);
        let longer = URL_SAFE_NO_PAD.encode(state.to_string());
        for bad in [
            foreign.clone(),
            format!("{longer}.{tag}"),
            format!("{body}."),
            format!("{body}.{}", foreign.split_once('.').unwrap().1),
            body.to_owned(),
            String::new(),
            "é.é".to_owned(),
            "x".repeat(MAX_STATE_BYTES + 1),
        ] {
            let refused = open(&states, "me", &retry(&call, &bad, yes()));
            assert!(refused.err().unwrap().contains("not valid"), "{bad:.80}");
        }
        let mut number = call.clone();
        number["requestState"] = json!(5);
        assert!(open(&states, "me", &number).is_err());
        assert!(open(&states, "me", &retry(&call, &own, yes())).is_ok());
    }

    #[test]
    fn without_a_usable_answer_the_question_is_asked_again() {
        let states = RequestStates::new().unwrap();
        let call = params("DELETE FROM t");
        let state = asked(&states, "me", &call);
        for answer in [Value::Null, json!("yes"), json!({"confirm": true})] {
            let input = open(&states, "me", &retry(&call, &state, answer)).unwrap();
            assert_eq!(input.ask("Run it?", json!({}), "db1"), None);
        }
        // Answers alone, without the state that asked for them, count for nothing.
        let mut bare = retry(&call, &state, yes());
        bare.as_object_mut().unwrap().remove("requestState");
        let input = open(&states, "me", &bare).unwrap();
        assert_eq!(input.ask("Run it?", json!({}), "db1"), None);
    }

    #[test]
    fn a_second_question_keeps_the_first_answer() {
        let states = RequestStates::new().unwrap();
        let call = params("CREATE TABLE t ()");
        let first = retry(&call, &asked(&states, "me", &call), yes());
        let input = open(&states, "me", &first).unwrap();
        assert_eq!(input.ask("Run it?", json!({}), "db1"), Some(yes()));
        assert_eq!(input.ask("Really?", json!({}), "db1"), None);
        let Outcome::Asked(question) = input.take_outcome() else {
            panic!("no question");
        };
        let request = request_digest("me", "tools/call", &call);
        let result = states.input_required(&request, question, input.answers());
        let state = result["requestState"].as_str().unwrap();
        // Unanswered, the state is not spent, so it must not bring the first yes.
        let input = open(&states, "me", &retry(&call, state, Value::Null)).unwrap();
        assert_eq!(input.ask("Run it?", json!({}), "db1"), None);
        let second = retry(&call, state, yes());
        let input = open(&states, "me", &second).unwrap();
        assert_eq!(input.ask("Run it?", json!({}), "db1"), Some(yes()));
        assert_eq!(input.ask("Really?", json!({}), "db1"), Some(yes()));
    }

    #[test]
    fn simultaneous_retries_spend_one_state_once() {
        let states = Arc::new(RequestStates::new().unwrap());
        let call = params("DELETE FROM t");
        let again = retry(&call, &asked(&states, "me", &call), yes());
        let accepted: usize = (0..16)
            .map(|_| {
                let (states, again) = (states.clone(), again.clone());
                std::thread::spawn(move || usize::from(open(&states, "me", &again).is_ok()))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .sum();
        assert_eq!(accepted, 1);
    }
}
