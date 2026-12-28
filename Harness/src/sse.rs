use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Счётчики llama-server относятся к одному запросу. Неизвестные значения остаются пустыми.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerTimings {
    pub prompt_n: Option<u64>,
    pub cache_n: Option<u64>,
    pub prompt_ms: Option<u64>,
    pub draft_n: Option<u64>,
    pub draft_n_accepted: Option<u64>,
    pub predicted_n: Option<u64>,
    pub predicted_ms: Option<u64>,
}

impl ServerTimings {
    fn parse(t: &Value) -> Self {
        let ms = |v: &Value| {
            v.as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0 && *n < u64::MAX as f64)
                .map(|n| n.round() as u64)
        };
        Self {
            prompt_n: t["prompt_n"].as_u64(),
            cache_n: t["cache_n"].as_u64(),
            prompt_ms: ms(&t["prompt_ms"]),
            draft_n: t["draft_n"].as_u64(),
            draft_n_accepted: t["draft_n_accepted"].as_u64(),
            predicted_n: t["predicted_n"].as_u64(),
            predicted_ms: ms(&t["predicted_ms"]),
        }
    }
}

/// Отсчёт от вызова backend.turn до первого содержательного события потока.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FirstInference {
    pub ttft_ms: Option<u64>,
    pub first_visible_ms: Option<u64>,
    #[serde(flatten)]
    pub server: ServerTimings,
}

impl FirstInference {
    pub(crate) fn observe(&mut self, ev: &StreamEvent, elapsed_ms: u64) {
        let visible = match ev {
            StreamEvent::Text(s) if !s.is_empty() => true,
            StreamEvent::Reasoning(s) if !s.is_empty() => false,
            StreamEvent::ToolCallDelta {
                name,
                arguments_delta,
                ..
            } if name.as_ref().is_some_and(|s| !s.is_empty())
                || arguments_delta.as_ref().is_some_and(|s| !s.is_empty()) =>
            {
                true
            }
            StreamEvent::InferenceStats(stats) => {
                self.server = stats.clone();
                return;
            }
            _ => return,
        };
        self.ttft_ms.get_or_insert(elapsed_ms);
        if visible {
            self.first_visible_ms.get_or_insert(elapsed_ms);
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum StreamEvent {
    Text(String),
    Reasoning(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    ToolCallsDone,
    InferenceStats(ServerTimings),
    Timings {
        tokens: u32,
        tps: f32,
        seconds: f32,
    },
    Limit,
    Done,
}
#[derive(Default)]
pub struct SseDecoder {
    pending: Vec<u8>,
    data: Vec<String>,
    done: bool,
    event_error: bool,
}
impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>> {
        self.pending.extend_from_slice(bytes);
        if self.pending.len() > 2 * 1024 * 1024 {
            bail!("Слишком большое событие SSE");
        }
        let mut out = vec![];
        while let Some(end) = self.pending.iter().position(|&c| c == b'\n') {
            let mut line = self.pending.drain(..=end).collect::<Vec<_>>();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = std::str::from_utf8(&line).context("Повреждённый UTF-8 в SSE")?;
            if line.is_empty() {
                if !self.data.is_empty() && !self.done {
                    let payload = self.data.join("\n");
                    self.data.clear();
                    if self.event_error {
                        bail!("Локальный сервер прислал событие ошибки SSE");
                    }
                    if payload == "[DONE]" {
                        self.done = true;
                        out.push(StreamEvent::Done);
                    } else {
                        let v: Value =
                            serde_json::from_str(&payload).context("Некорректное событие SSE")?;
                        if self.event_error || v.get("error").is_some() {
                            bail!("Локальный сервер вернул ошибку потока");
                        }
                        if let Some(choices) = v["choices"].as_array() {
                            for c in choices {
                                if c["finish_reason"].as_str() == Some("length") {
                                    out.push(StreamEvent::Limit);
                                }
                                if matches!(
                                    c["finish_reason"].as_str(),
                                    Some("error" | "content_filter")
                                ) {
                                    bail!(
                                        "Модель завершила ответ с ошибкой или ограничением содержимого"
                                    );
                                }
                                if let Some(s) = c["delta"]["content"].as_str() {
                                    out.push(StreamEvent::Text(s.into()));
                                }
                                if let Some(s) = c["delta"]["reasoning_content"]
                                    .as_str()
                                    .or_else(|| c["delta"]["reasoning"].as_str())
                                {
                                    out.push(StreamEvent::Reasoning(s.into()));
                                }
                                if let Some(calls) = c["delta"]["tool_calls"].as_array() {
                                    for tc in calls {
                                        let index = tc["index"].as_u64().unwrap_or(0) as usize;
                                        let id = tc["id"].as_str().map(str::to_owned);
                                        let name =
                                            tc["function"]["name"].as_str().map(str::to_owned);
                                        let arguments_delta =
                                            tc["function"]["arguments"].as_str().map(str::to_owned);
                                        if id.is_some()
                                            || name.is_some()
                                            || arguments_delta.is_some()
                                        {
                                            out.push(StreamEvent::ToolCallDelta {
                                                index,
                                                id,
                                                name,
                                                arguments_delta,
                                            });
                                        }
                                    }
                                }
                                if c["finish_reason"].as_str() == Some("tool_calls") {
                                    out.push(StreamEvent::ToolCallsDone);
                                }
                            }
                        }
                        if let Some(t) = v.get("timings") {
                            let stats = ServerTimings::parse(t);
                            if stats != ServerTimings::default() {
                                out.push(StreamEvent::InferenceStats(stats));
                            }
                            let tps = t["predicted_per_second"].as_f64().unwrap_or(0.0) as f32;
                            let tokens = t["predicted_n"].as_u64().unwrap_or(0) as u32;
                            let ms = t["predicted_ms"].as_f64().unwrap_or(0.0) as f32;
                            if tps > 0.0 && tokens > 0 {
                                out.push(StreamEvent::Timings {
                                    tokens,
                                    tps,
                                    seconds: (ms / 1000.0).max(0.001),
                                });
                            }
                        }
                    }
                }
                self.event_error = false;
            } else if let Some(x) = line.strip_prefix("data:") {
                self.data.push(x.strip_prefix(' ').unwrap_or(x).to_string());
            } else if let Some(x) = line.strip_prefix("event:") {
                self.event_error = x.trim() == "error";
            }
            if self.data.iter().map(|x| x.len()).sum::<usize>() > 2 * 1024 * 1024 {
                bail!("Слишком большое событие SSE");
            }
        }
        Ok(out)
    }
    pub fn finish(&self) -> Result<()> {
        if !self.done {
            bail!("Поток оборван до [DONE]; ответ неполный");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_inference_distinguishes_reasoning_and_text_without_recording_them() {
        let mut stats = FirstInference::default();
        let mut sse = SseDecoder::default();
        for (elapsed, frame) in [
            (1, r#"{"choices":[{"delta":{"content":""}}]}"#),
            (
                9,
                r#"{"choices":[{"delta":{"reasoning_content":"private"}}]}"#,
            ),
            (17, r#"{"choices":[{"delta":{"content":"visible text"}}]}"#),
            (19, r#"{"choices":[{"delta":{"content":"more"}}]}"#),
            (
                23,
                r#"{"timings":{"cache_n":22,"prompt_n":3,"prompt_ms":2.55,"predicted_n":7,"predicted_ms":19.1,"draft_n":6,"draft_n_accepted":4}}"#,
            ),
        ] {
            for event in sse.push(format!("data: {frame}\n\n").as_bytes()).unwrap() {
                stats.observe(&event, elapsed);
            }
        }
        let value = serde_json::to_value(&stats).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "ttft_ms":9,"first_visible_ms":17,"cache_n":22,"prompt_n":3,
                "prompt_ms":3,"predicted_n":7,"predicted_ms":19,"draft_n":6,"draft_n_accepted":4
            })
        );
        assert_eq!(
            serde_json::from_value::<FirstInference>(value).unwrap(),
            stats
        );
    }

    #[test]
    fn tool_name_counts_as_visible_but_metadata_does_not() {
        let mut stats = FirstInference::default();
        let tool = |name| StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("id".into()),
            name,
            arguments_delta: None,
        };
        stats.observe(&tool(None), 1);
        stats.observe(&tool(Some("read_file".into())), 15);
        assert_eq!(
            (stats.ttft_ms, stats.first_visible_ms),
            (Some(15), Some(15))
        );
        assert_eq!(stats.server.draft_n, None);
    }
}
