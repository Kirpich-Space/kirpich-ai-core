//! Моделезависимые адаптеры вызовов инструментов (Qwen/Hermes/Llama/Mistral),
//! детерминированное восстановление повреждённого JSON, валидация схемы и генератор GBNF-грамматик.
use crate::llama::ToolCall;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDialect {
    Auto,
    OpenAiNative,
    QwenXml,
    HermesTag,
    LlamaJson,
    MistralBracket,
    DeepSeekTag,
    KimiTag,
    GrokXml,
    GeminiCall,
    GlmTag,
    ClaudeXml,
    KlinkerKtp1,
}

/// Определяет предпочтительный диалект tool calling по имени модели.
pub fn detect_dialect(model_name: &str) -> ToolDialect {
    let m = model_name.to_ascii_lowercase();
    if m.contains("klinker") || m.contains("klnker") || m.contains("kirpich-space") {
        ToolDialect::KlinkerKtp1
    } else if m.contains("deepseek") {
        ToolDialect::DeepSeekTag
    } else if m.contains("kimi") || m.contains("moonshot") {
        ToolDialect::KimiTag
    } else if m.contains("grok") || m.contains("xai") {
        ToolDialect::GrokXml
    } else if m.contains("gemini") || m.contains("gemma") {
        ToolDialect::GeminiCall
    } else if m.contains("glm") {
        ToolDialect::GlmTag
    } else if m.contains("claude")
        || m.contains("opus")
        || m.contains("sonnet")
        || m.contains("haiku")
        || m.contains("fable")
    {
        ToolDialect::ClaudeXml
    } else if m.contains("qwen") || m.contains("qwq") {
        ToolDialect::QwenXml
    } else if m.contains("hermes") {
        ToolDialect::HermesTag
    } else if m.contains("mistral")
        || m.contains("ministral")
        || m.contains("devstral")
        || m.contains("codestral")
        || m.contains("mixtral")
    {
        ToolDialect::MistralBracket
    } else if m.contains("llama") || m.contains("granite") || m.contains("ibm") {
        ToolDialect::LlamaJson
    } else {
        ToolDialect::Auto
    }
}

/// Удаляет блоки размышлений (`<think>...</think>`, `<thought>...</thought>`,
/// `<|thought|>...<|/thought|>`, Klinker `<|thought_start|>...<|thought_end|>`, `<|plan|>...<|/plan|>`)
/// и сфабрикованные моделью `<|tool_result|>...<|/tool_result|>` перед разбором вызовов инструментов.
pub fn strip_reasoning_blocks(text: &str) -> String {
    let mut current = text.to_string();
    for (open, close) in [
        ("<think>", "</think>"),
        ("<thought>", "</thought>"),
        ("<|thought|>", "<|/thought|>"),
        ("<|thought_start|>", "<|thought_end|>"),
        ("<|plan|>", "<|/plan|>"),
        ("<|tool_result|>", "<|/tool_result|>"),
    ] {
        let mut out = String::with_capacity(current.len());
        let mut rest = current.as_str();
        while let Some(s) = rest.find(open) {
            out.push_str(&rest[..s]);
            let after_open = &rest[s + open.len()..];
            if let Some(e) = after_open.find(close) {
                rest = &after_open[e + close.len()..];
            } else {
                // Незакрытый блок мыслей в хвосте ответа — отбрасываем его целиком
                rest = "";
                break;
            }
        }
        out.push_str(rest);
        current = out;
    }
    current
}

/// Извлекает вызовы инструментов из текстового ответа моделей, когда сервер
/// не вернул нативный OpenAI `tool_calls`. Исполняются ТОЛЬКО имена из `allowed_tools`;
/// произвольный текст никогда не трактуется как инструмент.
pub fn extract_fallback_tool_calls(
    model_name: &str,
    text: &str,
    allowed_tools: &[&str],
) -> Vec<ToolCall> {
    if text.trim().is_empty() || allowed_tools.is_empty() {
        return Vec::new();
    }
    let cleaned = strip_reasoning_blocks(text);
    let text = cleaned.as_str();
    if text.trim().is_empty() {
        return Vec::new();
    }
    let dialect = detect_dialect(model_name);
    if dialect == ToolDialect::QwenXml {
        // Only a whole, single Qwen envelope can become a fallback action, never quoted prose.
        if let Some(inner) = text
            .trim()
            .strip_prefix("<tool_call>")
            .and_then(|s| s.strip_suffix("</tool_call>"))
        {
            let inner = inner.trim();
            if inner.starts_with("<function=") {
                if inner.contains("<tool_call>") || inner.contains("</tool_call>") {
                    return Vec::new();
                }
                return parse_qwen_xml_envelope(inner, allowed_tools)
                    .into_iter()
                    .collect();
            }
        }
    }

    let mut out = Vec::new();

    // 0. Klinker KTP-1: <|tool_call|>{"call_id":...,"name":...,"arguments":{...}}<|/tool_call|>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::KlinkerKtp1) {
        extract_ktp1_calls(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 1. DeepSeek: <｜tool▁call▁begin｜>function<｜tool▁sep｜>name\n```json\n{...}\n```<｜tool▁call▁end｜>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::DeepSeekTag) {
        extract_deepseek_calls(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 2. Kimi / Moonshot K2: <|tool_call_begin|>functions.name:0<|tool_call_argument_begin|>{...}<|tool_call_end|>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::KimiTag) {
        extract_kimi_calls(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 3. Grok / xAI: <xai:function_call name="..."><xai:parameter name="...">...</xai:parameter></xai:function_call>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::GrokXml) {
        extract_xml_param_calls(
            text,
            "<xai:function_call",
            "</xai:function_call>",
            "<xai:parameter",
            "</xai:parameter>",
            "grok",
            allowed_tools,
            &mut out,
        );
        if !out.is_empty() {
            return out;
        }
    }

    // 4. Claude / Anthropic XML fallback: <invoke name="..."><parameter name="...">...</parameter></invoke>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::ClaudeXml) {
        extract_xml_param_calls(
            text,
            "<invoke",
            "</invoke>",
            "<parameter",
            "</parameter>",
            "claude_xml",
            allowed_tools,
            &mut out,
        );
        if !out.is_empty() {
            return out;
        }
    }

    // 5. Универсальный протокол харнеса KAIC + Qwen / Hermes / GLM: <tool_call>...</tool_call>
    // Поддерживается для ВСЕХ семейств моделей (включая Gemini, Claude, GPT, Grok, Kimi, Mistral),
    // т.к. KAIC в prompt-режиме и через CliModelBackend просит модель использовать <tool_call>.
    extract_xml_tool_calls(text, allowed_tools, &mut out);
    if !out.is_empty() {
        return out;
    }

    // 6. Mistral: [TOOL_CALLS] [...] или [TOOL_CALLS]name[ARGS]{...}
    if matches!(
        dialect,
        ToolDialect::Auto | ToolDialect::MistralBracket | ToolDialect::LlamaJson
    ) {
        extract_mistral_calls(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 7. Llama / Granite: <function=name>{...}</function>
    if matches!(dialect, ToolDialect::Auto | ToolDialect::LlamaJson) {
        extract_llama_function_tags(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 8. Gemini / Gemma: call:name{...}
    if matches!(dialect, ToolDialect::Auto | ToolDialect::GeminiCall) {
        extract_gemini_call_syntax(text, allowed_tools, &mut out);
        if !out.is_empty() {
            return out;
        }
    }

    // 9. Явный ```json ... ``` блок или целиком JSON-объект ответа { "name": "...", "arguments": {...} }
    extract_fenced_or_whole_json(text, allowed_tools, &mut out);
    out
}

fn push_if_allowed(val: &Value, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let Some(obj) = val.as_object() else {
        return;
    };
    let Some(name) = obj
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| obj.get("tool").and_then(|v| v.as_str()))
    else {
        return;
    };
    let trimmed_name = name.trim();
    if !allowed_tools.contains(&trimmed_name) {
        return;
    }
    let args_val = obj
        .get("arguments")
        .or_else(|| obj.get("parameters"))
        .or_else(|| obj.get("args"));
    let arguments = match args_val {
        Some(Value::String(s)) => s.clone(),
        Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".into()),
        None => "{}".into(),
    };
    let idx = out.len();
    out.push(ToolCall {
        id: obj
            .get("call_id")
            .or_else(|| obj.get("id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("fallback_call_{idx}")),
        name: trimmed_name.to_string(),
        arguments,
    });
}

/// Извлекает пакетные вызовы Klinker Tool Protocol v1 (`KTP-1`):
/// `<|tool_call|>{"call_id":"t1_c1","name":"read_file","arguments":{"path":"main.rs"},"requires_human_approval":false}<|/tool_call|>`.
fn extract_ktp1_calls(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let open = "<|tool_call|>";
    let close = "<|/tool_call|>";
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let after_start = &rest[start + open.len()..];
        let Some(end) = after_start.find(close) else {
            break;
        };
        let inner = after_start[..end].trim();
        rest = &after_start[end + close.len()..];
        if let Ok(v) = parse_relaxed_json_value(inner) {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    push_if_allowed(item, allowed_tools, out);
                }
            } else {
                push_if_allowed(&v, allowed_tools, out);
            }
        }
    }
}

fn parse_qwen_xml_envelope(inner: &str, allowed: &[&str]) -> Option<ToolCall> {
    let (name, body) = inner.strip_prefix("<function=")?.split_once('>')?;
    if !allowed.contains(&name) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let mut body = body.strip_suffix("</function>")?.trim();
    let mut args = Map::new();
    while !body.is_empty() {
        let (key, tail) = body.strip_prefix("<parameter=")?.split_once('>')?;
        let (raw, next) = tail.split_once("</parameter>")?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || args.contains_key(key)
        {
            return None;
        }
        let value = raw.strip_prefix('\n').unwrap_or(raw);
        let value = value.strip_suffix('\n').unwrap_or(value);
        if key == "arguments" {
            if !args.is_empty() || !next.trim().is_empty() {
                return None;
            }
            let object: Value = serde_json::from_str(value).ok()?;
            if !object.is_object() {
                return None;
            }
            return Some(ToolCall {
                id: "qwen_xml_call".into(),
                name: name.into(),
                arguments: object.to_string(),
            });
        }
        args.insert(key.into(), Value::String(value.into()));
        body = next.trim();
    }
    Some(ToolCall {
        id: "qwen_xml_call".into(),
        name: name.into(),
        arguments: Value::Object(args).to_string(),
    })
}

fn extract_xml_tool_calls(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let mut rest = text;
    while let Some(start) = rest.find("<tool_call>") {
        let after_start = &rest[start + "<tool_call>".len()..];
        let Some(end) = after_start.find("</tool_call>") else {
            break;
        };
        let inner = after_start[..end].trim();
        rest = &after_start[end + "</tool_call>".len()..];
        if let Ok(v) = parse_relaxed_json_value(inner) {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    push_if_allowed(item, allowed_tools, out);
                }
            } else {
                push_if_allowed(&v, allowed_tools, out);
            }
            continue;
        }
        // Формат GLM-4: <tool_call>read_file\n<arg_key>path</arg_key><arg_value>src/lib.rs</arg_value></tool_call>
        if inner.contains("<arg_key>") {
            let name = inner.split('<').next().map(str::trim).unwrap_or("");
            if allowed_tools.contains(&name) {
                let mut args_map = Map::new();
                let mut scan = inner;
                while let Some(ks) = scan.find("<arg_key>") {
                    let after_k = &scan[ks + "<arg_key>".len()..];
                    let Some(ke) = after_k.find("</arg_key>") else {
                        break;
                    };
                    let key = after_k[..ke].trim();
                    let after_ke = &after_k[ke + "</arg_key>".len()..];
                    let Some(vs) = after_ke.find("<arg_value>") else {
                        break;
                    };
                    let after_v = &after_ke[vs + "<arg_value>".len()..];
                    let Some(ve) = after_v.find("</arg_value>") else {
                        break;
                    };
                    let val_raw = after_v[..ve].trim();
                    let val = serde_json::from_str::<Value>(val_raw)
                        .unwrap_or_else(|_| Value::String(val_raw.to_string()));
                    if !key.is_empty() {
                        args_map.insert(key.to_string(), val);
                    }
                    scan = &after_v[ve + "</arg_value>".len()..];
                }
                let idx = out.len();
                out.push(ToolCall {
                    id: format!("glm_call_{idx}"),
                    name: name.to_string(),
                    arguments: Value::Object(args_map).to_string(),
                });
            }
        }
    }
}

fn extract_deepseek_calls(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    for (begin_tok, sep_tok, end_tok) in [
        (
            "<｜tool▁call▁begin｜>",
            "<｜tool▁sep｜>",
            "<｜tool▁call▁end｜>",
        ),
        ("<|tool_call_begin|>", "<|tool_sep|>", "<|tool_call_end|>"),
    ] {
        let mut rest = text;
        while let Some(s) = rest.find(begin_tok) {
            let after = &rest[s + begin_tok.len()..];
            let Some(e) = after.find(end_tok) else {
                break;
            };
            let block = &after[..e];
            rest = &after[e + end_tok.len()..];
            let Some((_, after_sep)) = block.split_once(sep_tok) else {
                continue;
            };
            let mut lines = after_sep.trim().lines();
            let Some(name_line) = lines.next() else {
                continue;
            };
            let name = name_line.trim();
            if !allowed_tools.contains(&name) {
                continue;
            }
            let body: String = lines.collect::<Vec<_>>().join("\n");
            let args = parse_relaxed_json_value(&body)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "{}".into());
            let idx = out.len();
            out.push(ToolCall {
                id: format!("deepseek_call_{idx}"),
                name: name.to_string(),
                arguments: args,
            });
        }
    }
}

fn extract_kimi_calls(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let begin_tok = "<|tool_call_begin|>";
    let arg_tok = "<|tool_call_argument_begin|>";
    let end_tok = "<|tool_call_end|>";
    let mut rest = text;
    while let Some(s) = rest.find(begin_tok) {
        let after = &rest[s + begin_tok.len()..];
        let Some(e) = after.find(end_tok) else {
            break;
        };
        let block = &after[..e];
        rest = &after[e + end_tok.len()..];
        let Some((raw_header, raw_args)) = block.split_once(arg_tok) else {
            continue;
        };
        // Заголовок вида `functions.read_file:0` -> `read_file`
        let clean_name = raw_header
            .trim()
            .strip_prefix("functions.")
            .unwrap_or(raw_header.trim())
            .split(':')
            .next()
            .unwrap_or("")
            .trim();
        if !allowed_tools.contains(&clean_name) {
            continue;
        }
        let args = parse_relaxed_json_value(raw_args.trim())
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "{}".into());
        let idx = out.len();
        out.push(ToolCall {
            id: format!("kimi_call_{idx}"),
            name: clean_name.to_string(),
            arguments: args,
        });
    }
}

fn extract_xml_attr(tag_head: &str, attr: &str) -> Option<String> {
    let pat = format!("{attr}=\"");
    let start = tag_head.find(&pat)? + pat.len();
    let rest = &tag_head[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[allow(clippy::too_many_arguments)]
fn extract_xml_param_calls(
    text: &str,
    call_open: &str,
    call_close: &str,
    param_open: &str,
    param_close: &str,
    id_prefix: &str,
    allowed_tools: &[&str],
    out: &mut Vec<ToolCall>,
) {
    let mut rest = text;
    while let Some(s) = rest.find(call_open) {
        let after_open = &rest[s + call_open.len()..];
        let Some(gt) = after_open.find('>') else {
            break;
        };
        let head = &after_open[..gt];
        let body_start = &after_open[gt + 1..];
        let Some(e) = body_start.find(call_close) else {
            break;
        };
        let body = &body_start[..e];
        rest = &body_start[e + call_close.len()..];
        let Some(name) = extract_xml_attr(head, "name") else {
            continue;
        };
        let name_trimmed = name.trim();
        if !allowed_tools.contains(&name_trimmed) {
            continue;
        }
        let mut args_map = Map::new();
        let mut pscan = body;
        while let Some(ps) = pscan.find(param_open) {
            let pafter = &pscan[ps + param_open.len()..];
            let Some(pgt) = pafter.find('>') else {
                break;
            };
            let phead = &pafter[..pgt];
            let pbody_start = &pafter[pgt + 1..];
            let Some(pe) = pbody_start.find(param_close) else {
                break;
            };
            let val_raw = pbody_start[..pe].trim();
            pscan = &pbody_start[pe + param_close.len()..];
            if let Some(pname) = extract_xml_attr(phead, "name") {
                let val = serde_json::from_str::<Value>(val_raw)
                    .unwrap_or_else(|_| Value::String(val_raw.to_string()));
                args_map.insert(pname, val);
            }
        }
        let idx = out.len();
        out.push(ToolCall {
            id: format!("{id_prefix}_call_{idx}"),
            name: name_trimmed.to_string(),
            arguments: Value::Object(args_map).to_string(),
        });
    }
}

fn extract_gemini_call_syntax(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let mut rest = text;
    while let Some(pos) = rest.find("call:") {
        let after = &rest[pos + "call:".len()..];
        let Some(brace) = after.find('{') else {
            break;
        };
        let name = after[..brace].trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            rest = &after[brace..];
            continue;
        }
        let json_start = &after[brace..];
        // Ищем сбалансированную закрывающую `}`
        let mut depth = 0usize;
        let mut in_str = false;
        let mut esc = false;
        let mut end_idx = None;
        for (i, ch) in json_start.char_indices() {
            if in_str {
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '"' {
                    in_str = false;
                }
            } else {
                match ch {
                    '"' => in_str = true,
                    '{' => depth += 1,
                    '}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end_idx = Some(i + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(end_pos) = end_idx else {
            break;
        };
        let raw_obj = &json_start[..end_pos];
        rest = &json_start[end_pos..];
        if !allowed_tools.contains(&name) {
            continue;
        }
        let normalized = normalize_unquoted_json_keys(raw_obj);
        if let Ok(v) = parse_relaxed_json_value(&normalized) {
            let idx = out.len();
            out.push(ToolCall {
                id: format!("gemini_call_{idx}"),
                name: name.to_string(),
                arguments: v.to_string(),
            });
        }
    }
}

/// Поддержка синтаксиса Gemma/Gemini `call:read_file{path:"src/lib.rs"}` без кавычек у ключей.
fn normalize_unquoted_json_keys(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    let mut in_str = false;
    let mut esc = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if (ch.is_ascii_alphabetic() || ch == '_')
            && out
                .trim_end()
                .ends_with(|prev: char| prev == '{' || prev == ',')
        {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let mut look = i;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && chars[look] == ':' {
                out.push('"');
                out.push_str(&ident);
                out.push('"');
            } else {
                out.push_str(&ident);
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn extract_mistral_calls(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let Some(pos) = text.find("[TOOL_CALLS]") else {
        return;
    };
    let body = text[pos + "[TOOL_CALLS]".len()..].trim();
    if let Ok(v) = parse_relaxed_json_value(body) {
        if let Some(arr) = v.as_array() {
            for item in arr {
                push_if_allowed(item, allowed_tools, out);
            }
        } else {
            push_if_allowed(&v, allowed_tools, out);
        }
        return;
    }
    // Формат Mistral v3+: [TOOL_CALLS]read_file[ARGS]{"path":"a.py"}
    if let Some((raw_name, raw_args)) = body.split_once("[ARGS]") {
        let name = raw_name.trim();
        if allowed_tools.contains(&name) {
            let idx = out.len();
            out.push(ToolCall {
                id: format!("mistral_call_{idx}"),
                name: name.to_string(),
                arguments: raw_args.trim().to_string(),
            });
        }
    }
}

fn extract_llama_function_tags(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let mut rest = text;
    while let Some(start) = rest.find("<function=") {
        let after = &rest[start + "<function=".len()..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let name = after[..gt].trim();
        let after_gt = &after[gt + 1..];
        let Some(end) = after_gt.find("</function>") else {
            break;
        };
        let args_str = after_gt[..end].trim();
        rest = &after_gt[end + "</function>".len()..];
        if allowed_tools.contains(&name) {
            let idx = out.len();
            out.push(ToolCall {
                id: format!("llama_call_{idx}"),
                name: name.to_string(),
                arguments: if args_str.is_empty() {
                    "{}".into()
                } else {
                    args_str.to_string()
                },
            });
        }
    }
}

fn extract_fenced_or_whole_json(text: &str, allowed_tools: &[&str], out: &mut Vec<ToolCall>) {
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after_fence = &rest[start + 3..];
        let Some(nl) = after_fence.find('\n') else {
            break;
        };
        let lang = after_fence[..nl].trim().to_ascii_lowercase();
        let after_header = &after_fence[nl + 1..];
        let Some(end) = after_header.find("```") else {
            break;
        };
        let block = after_header[..end].trim();
        rest = &after_header[end + 3..];
        if (lang.is_empty() || lang == "json" || lang == "tool_call")
            && let Ok(v) = parse_relaxed_json_value(block)
        {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    push_if_allowed(item, allowed_tools, out);
                }
            } else {
                push_if_allowed(&v, allowed_tools, out);
            }
        }
    }
    if !out.is_empty() {
        return;
    }
    // Целиком JSON-ответ (без окружающего разговорного текста)
    let trimmed = text.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if let Ok(v) = parse_relaxed_json_value(trimmed) {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    push_if_allowed(item, allowed_tools, out);
                }
            } else {
                push_if_allowed(&v, allowed_tools, out);
            }
        }
    }
}

/// Убирает завершающие запятые перед `}` и `]` с учётом строковых литералов.
fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch_len;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if ch == ',' {
            let rest = input[i + ch_len..].trim_start();
            if rest.starts_with('}') || rest.starts_with(']') {
                i += ch_len;
                continue;
            }
        }
        out.push(ch);
        i += ch_len;
    }
    out
}

fn strip_markdown_fences(raw: &str) -> String {
    let t = raw.trim();
    if let Some(after) = t.strip_prefix("```") {
        if let Some(nl) = after.find('\n') {
            let body = &after[nl + 1..];
            if let Some(end) = body.rfind("```") {
                return body[..end].trim().to_string();
            }
            return body.trim().to_string();
        }
    }
    t.to_string()
}

fn balance_closing_delimiters(raw: &str) -> String {
    let mut stack = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                if stack.last().copied() == Some(ch) {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    if stack.is_empty() || stack.len() > 2 || in_str {
        return raw.to_string();
    }
    let mut repaired = raw.to_string();
    while let Some(close) = stack.pop() {
        repaired.push(close);
    }
    repaired
}

fn parse_relaxed_json_value(raw: &str) -> Result<Value, String> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        if let Value::String(inner) = v {
            return parse_relaxed_json_value(&inner);
        }
        return Ok(v);
    }
    let unfenced = strip_markdown_fences(raw);
    if let Ok(v) = serde_json::from_str::<Value>(&unfenced) {
        return Ok(v);
    }
    let balanced = balance_closing_delimiters(&unfenced);
    let balanced_no_trailing = strip_trailing_commas(&balanced);
    if let Ok(v) = serde_json::from_str::<Value>(&balanced_no_trailing) {
        return Ok(v);
    }
    let no_trailing = strip_trailing_commas(&unfenced);
    if let Ok(v) = serde_json::from_str::<Value>(&no_trailing) {
        return Ok(v);
    }
    // Если вокруг одного JSON-объекта остался посторонний текст (например комментарий модели)
    if let (Some(l), Some(r)) = (no_trailing.find('{'), no_trailing.rfind('}'))
        && r > l
    {
        let slice = &no_trailing[l..=r];
        if let Ok(v) = serde_json::from_str::<Value>(slice) {
            return Ok(v);
        }
        let slice_no_comma = strip_trailing_commas(slice);
        if let Ok(v) = serde_json::from_str::<Value>(&slice_no_comma) {
            return Ok(v);
        }
    }
    Err(format!(
        "Не удалось разобрать JSON аргументов: {}",
        raw.chars().take(120).collect::<String>()
    ))
}

/// Восстанавливает безопасные синтаксические дефекты JSON аргументов (fence, двойное
/// экранирование, хвостовые запятые, нехватка 1-2 закрывающих скобок) и валидирует
/// объект аргументов по JSON Schema определения инструмента (`required` + `properties.*.type`).
pub fn repair_and_validate_args(
    tool_name: &str,
    raw_args: &str,
    tool_defs: &[Value],
) -> Result<Value, String> {
    let mut parsed = if raw_args.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        parse_relaxed_json_value(raw_args)?
    };
    let Some(obj) = parsed.as_object() else {
        return Err(format!(
            "Аргументы инструмента {tool_name} должны быть JSON-объектом, получено: {parsed}"
        ));
    };

    let Some(def) = tool_defs
        .iter()
        .find(|d| d["function"]["name"].as_str() == Some(tool_name))
    else {
        return Err(format!("Неизвестный инструмент: {tool_name}"));
    };
    let params = &def["function"]["parameters"];
    if let Some(required) = params["required"].as_array() {
        for req in required {
            let Some(key) = req.as_str() else { continue };
            if !obj.contains_key(key) || obj[key].is_null() {
                return Err(format!(
                    "Отсутствует обязательный параметр «{key}» для инструмента {tool_name}"
                ));
            }
        }
    }
    if let Some(props) = params["properties"].as_object() {
        for (k, v) in obj {
            if let Some(schema) = props.get(k)
                && let Some(expected_type) = schema["type"].as_str()
            {
                let type_ok = match expected_type {
                    "string" => v.is_string(),
                    "integer" => v.is_i64() || v.is_u64(),
                    "number" => v.is_number(),
                    "boolean" => v.is_boolean(),
                    "array" => v.is_array(),
                    "object" => v.is_object(),
                    _ => true,
                };
                if !type_ok {
                    return Err(format!(
                        "Параметр «{k}» инструмента {tool_name} должен иметь тип {expected_type}"
                    ));
                }
            }
        }
    }
    // Small models sometimes put the program in argv as well. This exact
    // spelling has three operands, while diff -u requires two.
    if tool_name == "run_check"
        && parsed["program"] == "diff"
        && let Some(args) = parsed["args"].as_array_mut()
        && matches!(args.as_slice(), [dup, flag, left, right]
            if dup == "diff" && flag == "-u"
                && [left, right].into_iter().all(|arg| arg.as_str()
                    .is_some_and(|path| !path.is_empty() && !path.starts_with('-'))))
    {
        args.remove(0);
    }
    Ok(parsed)
}

/// Генерирует GBNF-грамматику для llama.cpp, ограничивающую вывод структурированным
/// вызовом одного из разрешённых инструментов `{"name": "<tool>", "arguments": {...}}`.
pub fn build_tool_call_gbnf(tool_names: &[&str]) -> String {
    let names_rule = if tool_names.is_empty() {
        "\"\\\"unknown\\\"\"".to_string()
    } else {
        tool_names
            .iter()
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .map(|n| format!("\"\\\"{n}\\\"\""))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    format!(
        "root ::= ws \"{{\\n\"? ws \"\\\"name\\\"\" ws \":\" ws tool-name ws \",\" ws \"\\\"arguments\\\"\" ws \":\" ws obj ws \"}}\" ws\n\
         tool-name ::= {names_rule}\n\
         obj ::= \"{{\" ws (pair (ws \",\" ws pair)*)? ws \"}}\"\n\
         pair ::= string ws \":\" ws value\n\
         arr ::= \"[\" ws (value (ws \",\" ws value)*)? ws \"]\"\n\
         value ::= obj | arr | string | number | \"true\" | \"false\" | \"null\"\n\
         string ::= \"\\\"\" ([^\"\\\\\\x7F\\x00-\\x1F] | \"\\\\\" ([\"\\\\bfnrt/] | \"u\" [0-9a-fA-F]{{4}}))* \"\\\"\"\n\
         number ::= \"-\"? ([0-9] | [1-9][0-9]*) (\".\" [0-9]+)? ([eE] [+-]? [0-9]+)?\n\
         ws ::= [ \\t\\n\\r]*"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::tool_definitions;

    #[test]
    fn run_check_repairs_duplicate_diff_program_without_changing_valid_operands() {
        let definitions = crate::agent::tool_definitions(false);
        for (raw, expected) in [
            (
                r#"{"program":"diff","args":["diff","-u","expected.txt","answer.txt"]}"#,
                vec!["-u", "expected.txt", "answer.txt"],
            ),
            (
                r#"{"program":"diff","args":["diff","answer.txt"]}"#,
                vec!["diff", "answer.txt"],
            ),
        ] {
            let args = repair_and_validate_args("run_check", raw, &definitions).unwrap();
            assert_eq!(args["args"], serde_json::json!(expected));
        }
    }

    #[test]
    fn extracts_qwen_hermes_llama_mistral_and_ignores_plain_prose() {
        let allowed = ["read_file", "edit_file", "run_check"];

        let qwen = "Думаю...\n<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"src/main.rs\"}}\n</tool_call>";
        let qc = extract_fallback_tool_calls("Qwen2.5-Coder", qwen, &allowed);
        assert_eq!(qc.len(), 1);
        assert_eq!(qc[0].name, "read_file");

        let llama = "<function=edit_file>{\"path\":\"a.py\",\"old_text\":\"1\",\"new_text\":\"2\"}</function>";
        let lc = extract_fallback_tool_calls("Llama-3.2", llama, &allowed);
        assert_eq!(lc.len(), 1);
        assert_eq!(lc[0].name, "edit_file");

        let mistral = "[TOOL_CALLS] [{\"name\":\"run_check\",\"arguments\":{\"program\":\"pytest\",\"args\":[]}}]";
        let mc = extract_fallback_tool_calls("Mistral-Small", mistral, &allowed);
        assert_eq!(mc.len(), 1);
        assert_eq!(mc[0].name, "run_check");

        // Произвольный текст или запрещённое имя инструмента НЕ парсятся
        let prose = "Я бы вызвал read_file(path='a.py') и rm_rf()";
        assert!(extract_fallback_tool_calls("Auto", prose, &allowed).is_empty());
        let disallowed =
            "<tool_call>{\"name\":\"shell_exec\",\"arguments\":{\"cmd\":\"id\"}}</tool_call>";
        assert!(extract_fallback_tool_calls("Qwen", disallowed, &allowed).is_empty());
    }

    #[test]
    fn repairs_malformed_json_and_rejects_missing_required_fields() {
        let defs = tool_definitions(false);
        // Trailing comma + fence + missing brace -> repaired
        let repaired = repair_and_validate_args(
            "read_file",
            "```json\n{\"path\": \"lib.rs\", \"start_line\": 1,\n```",
            &defs,
        )
        .unwrap();
        assert_eq!(repaired["path"], "lib.rs");
        assert_eq!(repaired["start_line"], 1);

        // Trailing comma with string containing `,}` is NOT mangled
        let s = repair_and_validate_args(
            "edit_file",
            "{\"path\":\"a.rs\",\"old_text\":\"a,}\",\"new_text\":\"b\",}",
            &defs,
        )
        .unwrap();
        assert_eq!(s["old_text"], "a,}");

        // Double-encoded string -> unwrapped
        let inner_quoted = serde_json::to_string("{\"path\":\"x.py\"}").unwrap();
        let unwrapped = repair_and_validate_args("read_file", &inner_quoted, &defs).unwrap();
        assert_eq!(unwrapped["path"], "x.py");

        // Missing required field -> error (does not fabricate)
        assert!(repair_and_validate_args("read_file", "{}", &defs).is_err());
        // Wrong parameter type -> error
        assert!(repair_and_validate_args("read_file", "{\"path\": 123}", &defs).is_err());
    }

    #[test]
    fn extracts_deepseek_kimi_grok_gemini_glm_claude_and_strips_think_blocks() {
        let allowed = ["read_file", "edit_file", "run_check"];

        // Мысли с примером JSON не должны вызывать инструмент, а реальный вызов после </think> — должен
        let deepseek = "<think>Например {\"name\":\"edit_file\",\"arguments\":{\"path\":\"bad.rs\"}}</think>\n<｜tool▁call▁begin｜>function<｜tool▁sep｜>read_file\n```json\n{\"path\":\"src/lib.rs\"}\n```<｜tool▁call▁end｜>";
        let ds = extract_fallback_tool_calls("deepseek-r1", deepseek, &allowed);
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].name, "read_file");
        assert!(ds[0].arguments.contains("src/lib.rs"));

        let kimi = "<|tool_call_begin|>functions.read_file:0<|tool_call_argument_begin|>{\"path\":\"Cargo.toml\"}<|tool_call_end|>";
        let km = extract_fallback_tool_calls("kimi-k2.5", kimi, &allowed);
        assert_eq!(km.len(), 1);
        assert_eq!(km[0].name, "read_file");

        let grok = "<xai:function_call name=\"edit_file\"><xai:parameter name=\"path\">a.rs</xai:parameter><xai:parameter name=\"old_text\">1</xai:parameter><xai:parameter name=\"new_text\">2</xai:parameter></xai:function_call>";
        let gk = extract_fallback_tool_calls("grok-4", grok, &allowed);
        assert_eq!(gk.len(), 1);
        assert_eq!(gk[0].name, "edit_file");
        assert!(gk[0].arguments.contains("\"path\":\"a.rs\""));

        let gemini = "<thought>checking</thought>call:read_file{path:\"README.md\"}";
        let gm = extract_fallback_tool_calls("gemini-4-neon", gemini, &allowed);
        assert_eq!(gm.len(), 1);
        assert_eq!(gm[0].name, "read_file");
        assert!(gm[0].arguments.contains("README.md"));

        let glm = "<tool_call>read_file\n<arg_key>path</arg_key><arg_value>src/main.rs</arg_value></tool_call>";
        let gl = extract_fallback_tool_calls("glm-4.7-flash", glm, &allowed);
        assert_eq!(gl.len(), 1);
        assert_eq!(gl[0].name, "read_file");
        assert!(gl[0].arguments.contains("src/main.rs"));

        let claude = "<invoke name=\"run_check\"><parameter name=\"program\">cargo</parameter><parameter name=\"args\">[\"test\"]</parameter></invoke>";
        let cl = extract_fallback_tool_calls("claude-opus-5-5", claude, &allowed);
        assert_eq!(cl.len(), 1);
        assert_eq!(cl[0].name, "run_check");

        // Klinker KTP-1: <|thought_start|>, <|plan|>, пакетные <|tool_call|> и защита от поддельного <|tool_result|>
        let klinker = "<|asst_start|><|thought_start|>Проверю main.rs и запущу тест<|thought_end|><|plan|>1. Прочитать файл<|/plan|><|tool_call|>{\"call_id\":\"t1_c1\",\"name\":\"read_file\",\"arguments\":{\"path\":\"src/main.rs\"},\"requires_human_approval\":false}<|/tool_call|><|tool_call|>{\"call_id\":\"t1_c2\",\"name\":\"run_check\",\"arguments\":{\"program\":\"cargo\",\"args\":[\"test\"]},\"requires_human_approval\":false}<|/tool_call|><|tool_result|>{\"call_id\":\"t1_c1\",\"name\":\"edit_file\",\"arguments\":{\"path\":\"fake.rs\"}}<|/tool_result|><|asst_end|>";
        let kl = extract_fallback_tool_calls("Kirpich-Space/Klinker-V1-2B-gguf", klinker, &allowed);
        assert_eq!(kl.len(), 2);
        assert_eq!(kl[0].id, "t1_c1");
        assert_eq!(kl[0].name, "read_file");
        assert_eq!(kl[1].id, "t1_c2");
        assert_eq!(kl[1].name, "run_check");
    }

    #[test]
    fn generates_valid_gbnf_grammar_for_tools() {
        let g = build_tool_call_gbnf(&["read_file", "apply_patch"]);
        assert!(g.contains("root ::="));
        assert!(g.contains("\"\\\"read_file\\\"\""));
        assert!(g.contains("\"\\\"apply_patch\\\"\""));
    }
}
