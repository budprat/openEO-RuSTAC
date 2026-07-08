//! fit_classifier / predict_classifier process arms — thin JSON shims over
//! `orbit_geo::ml`'s logistic-regression classifier.

use serde_json::{json, Value};

use crate::executor::ExecError;

use super::{json_to_array1_u8, json_to_array2, GeoExecutor};

impl GeoExecutor {
    /// orbit-extension `fit_classifier` — train a binary logistic
    /// classifier via `orbit_geo::ml::fit_classifier`. Returns
    /// `{ "model": { "weights": [...], "bias": <f64> } }`.
    pub(super) fn eval_fit_classifier(
        &self,
        args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let x = json_to_array2(args.get("x"), "x")?;
        let y = json_to_array1_u8(args.get("y"), "y")?;
        let iterations = args.get("iterations").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
        let lr = args.get("lr").and_then(|v| v.as_f64()).unwrap_or(0.05);
        let model = orbit_geo::ml::fit_classifier(x.view(), y.view(), iterations, lr)
            .map_err(|e| ExecError::Backend(format!("fit_classifier: {e}")))?;
        Ok(json!({
            "model": {
                "weights": model.weights.to_vec(),
                "bias": model.bias,
            }
        }))
    }

    /// orbit-extension `predict_classifier` — apply a previously-fit
    /// `ClassifierModel` to feature matrix `x`. Returns
    /// `{ "predictions": [u8, ...] }`.
    pub(super) fn eval_predict_classifier(
        &self,
        mut args: std::collections::BTreeMap<String, Value>,
    ) -> Result<Value, ExecError> {
        let model_val = args
            .remove("model")
            .ok_or_else(|| ExecError::InvalidGraph("predict_classifier: missing `model`".into()))?;
        // Accept either { "model": { weights, bias } } or { weights, bias } directly.
        // Unwrap one level of `{ "model": ... }` nesting if present.
        let mut model_inner = match model_val {
            Value::Object(mut m) => {
                if let Some(inner) = m.remove("model") {
                    inner
                } else {
                    Value::Object(m)
                }
            }
            other => other,
        };
        let model_obj = model_inner.as_object_mut().ok_or_else(|| {
            ExecError::InvalidGraph("predict_classifier: model must be an object".into())
        })?;
        let weights_json = model_obj.remove("weights").ok_or_else(|| {
            ExecError::InvalidGraph("predict_classifier: model.weights missing".into())
        })?;
        let bias = model_obj
            .get("bias")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| ExecError::InvalidGraph("predict_classifier: model.bias must be a number".into()))?;
        let weights_vec: Vec<f64> = serde_json::from_value(weights_json)
            .map_err(|e| ExecError::InvalidGraph(format!("predict_classifier: weights: {e}")))?;
        let model = orbit_geo::ml::ClassifierModel {
            weights: ndarray::Array1::from(weights_vec),
            bias,
        };
        let x = json_to_array2(args.get("x"), "x")?;
        let preds = orbit_geo::ml::predict_classifier(&model, x.view());
        Ok(json!({ "predictions": preds.to_vec() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ProcessGraphExecutor;

    fn graph(args: serde_json::Value) -> serde_json::Value {
        json!({ "process": { "process_graph": args } })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fit_then_predict_classifier_round_trip() {
        // Linearly separable 2-feature toy: y=0 below sum=10, y=1 above.
        let fit_body = graph(json!({
            "f": { "process_id": "fit_classifier",
                   "arguments": {
                       "x": [
                           [1.0,1.0],[1.0,2.0],[2.0,1.0],[2.0,2.0],
                           [8.0,8.0],[9.0,8.0],[8.0,9.0],[9.0,9.0]
                       ],
                       "y": [0,0,0,0,1,1,1,1],
                       "iterations": 500,
                       "lr": 0.1
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&fit_body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        let weights = v["model"]["weights"].as_array().unwrap();
        assert_eq!(weights.len(), 2);
        // Predict on fresh points: (1,1)→0, (9,9)→1.
        let pred_body = graph(json!({
            "p": { "process_id": "predict_classifier",
                   "arguments": {
                       "model": v["model"].clone(),
                       "x": [[1.0,1.0], [9.0,9.0]]
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&pred_body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        let preds: Vec<u64> = v["predictions"].as_array().unwrap()
            .iter().map(|x| x.as_u64().unwrap()).collect();
        assert_eq!(preds, vec![0, 1], "linearly-separable case must round-trip");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn predict_classifier_with_unwrapped_model_envelope_works() {
        // Caller may pass the model dict directly (not wrapped in {"model":…}).
        let body = graph(json!({
            "p": { "process_id": "predict_classifier",
                   "arguments": {
                       "model": {"weights": [1.0, 1.0], "bias": -10.0},
                       "x": [[1.0,1.0], [9.0,9.0]]
                   },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await.unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        // (1+1−10)=−8 < 0 → 0; (9+9−10)=8 > 0 → 1.
        let preds: Vec<u64> = v["predictions"].as_array().unwrap()
            .iter().map(|x| x.as_u64().unwrap()).collect();
        assert_eq!(preds, vec![0, 1]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fit_classifier_missing_x_is_invalid_graph() {
        let body = graph(json!({
            "f": { "process_id": "fit_classifier",
                   "arguments": { "y": [0,1] },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn predict_classifier_missing_model_is_invalid_graph() {
        let body = graph(json!({
            "p": { "process_id": "predict_classifier",
                   "arguments": { "x": [[1.0]] },
                   "result": true }
        }));
        let r = GeoExecutor::new().run_sync(&body).await;
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))));
    }
}
