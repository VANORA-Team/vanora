//! Radius decision requests and answer validation.

use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::runtime::classifier::{
    ClassifierAnswer, ClassifierContext, ClassifierFuture, ClassifierModel, ClassifierOptions,
    ClassifierProvider, ClassifierQuestion, ClassifierResult, ClassifierSignal,
    ClassifierStopReason, ClassifierUsage, estimate_usage, js_ordered_entries, token_count,
};
use crate::runtime::classifier_transport::{decision_endpoint, post_decision_request};

const LABEL: &str = "Radius Decision";

pub(super) struct RadiusClassifier;

impl ClassifierProvider for RadiusClassifier {
    fn classify<'a>(
        &'a self,
        model: &'a ClassifierModel,
        context: &'a ClassifierContext,
        options: &'a ClassifierOptions,
    ) -> ClassifierFuture<'a> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or_default();
        Box::pin(async move {
            let mut result = ClassifierResult {
                api: model.api,
                provider: model.provider.clone(),
                model: model.id.clone(),
                answers: IndexMap::new(),
                response_id: None,
                usage: None,
                stop_reason: ClassifierStopReason::Stop,
                error_message: None,
                timestamp,
            };
            if let Err(message) = classify_request(model, context, options, &mut result).await {
                result.stop_reason = if options
                    .signal
                    .as_ref()
                    .is_some_and(ClassifierSignal::is_aborted)
                {
                    ClassifierStopReason::Aborted
                } else {
                    ClassifierStopReason::Error
                };
                result.error_message = Some(message);
            }
            result
        })
    }
}

async fn classify_request(
    model: &ClassifierModel,
    context: &ClassifierContext,
    options: &ClassifierOptions,
    result: &mut ClassifierResult,
) -> Result<(), String> {
    let endpoint = decision_endpoint(&model.base_url, LABEL, "decision")?;
    let mut payload = json!({"model": model.id, "context": context});
    // ClassifierImage stores the bytes and MIME type. Radius also requires the block tag.
    if let Some(images) = payload["context"]
        .get_mut("images")
        .and_then(Value::as_array_mut)
    {
        for image in images {
            image["type"] = json!("image");
        }
    }
    if let Some(session_id) = &options.session_id {
        payload["options"] = json!({"sessionId": session_id});
    }
    let body = post_decision_request(
        LABEL,
        &endpoint,
        model,
        options,
        payload,
        !context.images.is_empty(),
    )
    .await?;
    // A rejected answer can still be billable. Keep its usage without returning partial results.
    result.response_id = body
        .get("responseId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    result.usage = parse_usage(body.get("usage"), model);
    let answers = body
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{LABEL} returned an unexpected response"))?;
    result.answers = js_ordered_entries(context.questions.iter())
        .into_iter()
        .map(|(id, question)| {
            let raw = answers
                .get(id)
                .ok_or_else(|| format!("{LABEL} returned no answer for {id}"))?;
            let answer: ClassifierAnswer = serde_json::from_value(raw.clone())
                .map_err(|error| format!("{LABEL} returned an invalid answer for {id}: {error}"))?;
            if !valid_answer(question, &answer) {
                return Err(format!(
                    "{LABEL} returned an answer outside the criteria for {id}"
                ));
            }
            Ok((id.clone(), answer))
        })
        .collect::<Result<_, String>>()?;
    Ok(())
}

fn valid_answer(question: &ClassifierQuestion, answer: &ClassifierAnswer) -> bool {
    let unit = 0.0..=1.0;
    match (question, answer) {
        (ClassifierQuestion::Bool { .. }, ClassifierAnswer::Bool { probability }) => {
            unit.contains(probability)
        }
        (
            ClassifierQuestion::Score { criteria, .. },
            ClassifierAnswer::Score { score, confidence },
        ) => {
            unit.contains(confidence)
                && (0.0..=criteria.len().saturating_sub(1) as f64).contains(score)
        }
        (
            ClassifierQuestion::Choice { criteria, .. },
            ClassifierAnswer::Choice {
                choice,
                probabilities,
                confidence,
            },
        ) => {
            unit.contains(confidence)
                && criteria.contains_key(choice)
                && probabilities.iter().all(|(key, probability)| {
                    criteria.contains_key(key) && unit.contains(probability)
                })
        }
        _ => false,
    }
}

fn parse_usage(raw: Option<&Value>, model: &ClassifierModel) -> Option<ClassifierUsage> {
    let raw = raw?.as_object()?;
    let billed = raw.get("cost").filter(|cost| cost["total"].is_number());
    if billed.is_none()
        && !["input", "output"]
            .iter()
            .any(|field| raw.get(*field).is_some_and(Value::is_number))
    {
        return None;
    }
    let mut usage = estimate_usage(
        model,
        token_count(raw.get("input")),
        token_count(raw.get("output")),
        token_count(raw.get("cacheRead")),
        token_count(raw.get("cacheWrite")),
    );
    if let Some(total) = raw
        .get("totalTokens")
        .and_then(Value::as_f64)
        .filter(|v| *v >= 0.0)
    {
        usage.total_tokens = total;
    }
    if let Some(cost) = billed {
        usage.cost.input = token_count(cost.get("input"));
        usage.cost.output = token_count(cost.get("output"));
        usage.cost.cache_read = token_count(cost.get("cacheRead"));
        usage.cost.cache_write = token_count(cost.get("cacheWrite"));
        usage.cost.total = token_count(cost.get("total"));
        usage.cost.total_from_provider = cost["totalFromProvider"].as_bool().unwrap_or(true);
    }
    Some(usage)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::runtime::{
        ClassifierAnswer, ClassifierContext, ClassifierModel, ClassifierOptions,
        ClassifierStopReason,
        classifier::test_support::{MockResponse, MockTransport},
        classify,
    };

    #[tokio::test]
    async fn radius_decisions_preserve_billing_and_reject_answers_outside_the_rubric() {
        let model: ClassifierModel = serde_json::from_value(json!({
            "id":"test-cls","name":"Test","provider":"radius","api":"pi-decision",
            "input":["text"],"contextWindow":1024,"baseUrl":"https://radius.example.test/v1/",
            "cost":{"input":0.5,"output":0,"cacheRead":0,"cacheWrite":0}
        }))
        .unwrap();
        let context: ClassifierContext = serde_json::from_value(json!({
            "state":{"text":"draft"},
            "questions":{
                "keep":{"type":"bool","instructions":"Keep?","criteria":{"true":"yes","false":"no"}},
                "grade":{"type":"score","instructions":"Rate","criteria":["bad","good"]},
                "tag":{"type":"choice","instructions":"Tag","criteria":{"ok":"usable","bad":"unusable"}}
            }
        }))
        .unwrap();
        let mut response = json!({
            "responseId":"r1","usage":{"input":15,"cacheRead":4,"cost":{"total":0.03}},
            "answers":{
                "keep":{"type":"bool","probability":0.8},
                "grade":{"type":"score","score":1,"confidence":0.6},
                "tag":{"type":"choice","choice":"ok","probabilities":{"ok":0.9,"bad":0.1},"confidence":0.9}
            }
        });
        let mut responses = vec![MockResponse::json(&response)];
        response["answers"]["tag"]["probabilities"]["unknown"] = json!(0.1);
        responses.push(MockResponse::json(&response));
        let transport = MockTransport::with_responses(responses);
        let options = ClassifierOptions {
            api_key: Some("key".into()),
            session_id: Some("local-test".into()),
            http_transport: Some(transport.clone()),
            ..Default::default()
        };
        let result = classify(&model, &context, &options).await;
        assert_eq!(result.stop_reason, ClassifierStopReason::Stop);
        assert_eq!(
            transport.request(0).url,
            "https://radius.example.test/v1/decision"
        );
        let body = transport.request_body(0);
        assert_eq!(body["context"]["state"]["text"], "draft");
        assert_eq!(body["options"], json!({"sessionId":"local-test"}));
        assert_eq!(body["context"]["questions"]["tag"]["type"], "choice");
        assert!(body["context"].get("images").is_none());
        assert_eq!(
            result.answers["keep"],
            ClassifierAnswer::Bool { probability: 0.8 }
        );
        assert_eq!(
            result.answers["grade"],
            ClassifierAnswer::Score {
                score: 1.0,
                confidence: 0.6
            }
        );
        let usage = result.usage.unwrap();
        assert_eq!(usage.cost.total, 0.03);
        assert_eq!(usage.total_tokens, 19.0);
        let invalid = classify(&model, &context, &options).await;
        assert_eq!(invalid.stop_reason, ClassifierStopReason::Error);
        assert!(invalid.answers.is_empty());
        assert_eq!(invalid.response_id.as_deref(), Some("r1"));
        assert_eq!(invalid.usage.unwrap().cost.total, 0.03);
    }
}
