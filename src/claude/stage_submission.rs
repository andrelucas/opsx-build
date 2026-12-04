use std::time::{Duration, Instant};

use serde_json::Value;

use super::{StageProtocol, StageResult, structured_stage_result};
use crate::state::Stage;

/// Claude can acknowledge a stage result and keep the print process alive for monitors.
pub(crate) struct StageSubmission<'a> {
    session: &'a str,
    stage: Stage,
    call: Option<String>,
    input: Value,
    accepted: Option<(Instant, StageResult)>,
}

impl<'a> StageSubmission<'a> {
    pub(crate) fn for_request(
        session: &'a str,
        protocol: StageProtocol,
        stage: Option<&str>,
    ) -> Option<Self> {
        let stage = match protocol {
            StageProtocol::Verify => Stage::Verify,
            StageProtocol::Worker if stage == Some(Stage::Apply.title()) => Stage::Apply,
            _ => return None,
        };
        Some(Self {
            session,
            stage,
            call: None,
            input: Value::Null,
            accepted: None,
        })
    }

    pub(crate) fn clear(&mut self) {
        self.call = None;
        self.input = Value::Null;
        self.accepted = None;
    }

    pub(crate) fn finish_at(&self) -> Option<Instant> {
        self.accepted
            .as_ref()
            .map(|(at, _)| *at + Duration::from_secs(2))
    }

    pub(crate) fn into_result(self) -> Option<StageResult> {
        self.accepted.map(|(_, report)| report)
    }

    fn accepts_input(&self) -> bool {
        if !self.input["summary"].is_string() {
            return false;
        }
        match self.stage {
            // The worker schema has exactly two fields. An intermediate
            // INCOMPLETE submission can be followed by more work in this turn.
            Stage::Apply => {
                self.input["opsx_status"] == "READY"
                    && self
                        .input
                        .as_object()
                        .is_some_and(|fields| fields.len() == 2)
            }
            Stage::Verify => {
                matches!(
                    self.input["opsx_status"].as_str(),
                    Some("VERIFIED" | "RETRY" | "BLOCKED" | "INCOMPLETE")
                ) && self.input["review"].is_object()
            }
            _ => false,
        }
    }

    pub(crate) fn observe(&mut self, line: &str) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if event["session_id"].as_str() != Some(self.session)
            || !event["parent_tool_use_id"].is_null()
            || event["isReplay"] == true
        {
            return;
        }
        let Some(blocks) = event.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        for block in blocks {
            match (event["type"].as_str(), block["type"].as_str()) {
                (Some("assistant"), Some("tool_use")) => {
                    if block["name"] != "StructuredOutput" {
                        self.clear();
                        continue;
                    }
                    if self.input != block["input"] {
                        self.accepted = None;
                        self.input = block["input"].clone();
                    }
                    self.call = block["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned);
                }
                (Some("user"), Some("tool_result"))
                    if self.call.is_some()
                        && self.call.as_deref() == block["tool_use_id"].as_str() =>
                {
                    self.call = None;
                    let content = &block["content"];
                    let text = content
                        .as_str()
                        .or_else(|| match content.as_array()?.as_slice() {
                            [part] if part["type"] == "text" => part["text"].as_str(),
                            _ => None,
                        });
                    let succeeded = match block.get("is_error") {
                        Some(flag) => flag.as_bool() == Some(false),
                        None => text == Some("Structured output provided successfully"),
                    };
                    if !succeeded {
                        self.clear();
                    } else if self.accepted.is_none()
                        && self.accepts_input()
                        && let Ok(report) = structured_stage_result(&self.input, Some(self.session))
                    {
                        self.accepted = Some((Instant::now(), report));
                    }
                }
                _ => {}
            }
        }
    }
}
