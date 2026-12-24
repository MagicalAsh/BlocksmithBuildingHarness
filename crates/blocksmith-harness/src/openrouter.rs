use serde::Deserialize;
use std::time::Duration;

const MODEL_LIST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Default, Deserialize)]
pub struct OpenRouterCatalog {
    pub data: Vec<ModelEntry>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub architecture: Option<Architecture>,
    pub supported_parameters: Option<Vec<String>>,
    pub default_parameters: Option<DefaultParameters>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Architecture {
    pub input_modalities: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DefaultParameters {
    pub temperature: Option<f64>,
}

impl ModelEntry {
    pub fn supports_image_input(&self) -> Option<bool> {
        self.architecture
            .as_ref()
            .and_then(|architecture| architecture.input_modalities.as_ref())
            .map(|modalities| modalities.iter().any(|modality| modality == "image"))
    }

    pub fn supports_temperature(&self) -> Option<bool> {
        self.supported_parameters.as_ref().map(|parameters| {
            parameters
                .iter()
                .any(|parameter| parameter == "temperature")
        })
    }

    pub fn default_temperature(&self) -> Option<f64> {
        self.default_parameters
            .as_ref()
            .and_then(|parameters| parameters.temperature)
    }
}

impl OpenRouterCatalog {
    pub fn model(&self, model_id: &str) -> Option<&ModelEntry> {
        self.data.iter().find(|model| model.id == model_id)
    }

    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    pub async fn fetch(base_url: &str, api_key: Option<&str>) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(MODEL_LIST_TIMEOUT)
            .build()
            .map_err(|_| "could not create the OpenRouter metadata client".to_string())?;
        let url = format!("{}/models", base_url.trim_end_matches('/'));
        let mut request = client.get(url);
        if let Some(api_key) = api_key.filter(|key| !key.is_empty()) {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|_| "OpenRouter model metadata request failed".to_string())?
            .error_for_status()
            .map_err(|error| {
                format!(
                    "OpenRouter model metadata request failed with status {}",
                    error
                        .status()
                        .map_or_else(|| "unknown".to_string(), |status| status.to_string())
                )
            })?;
        let body = response
            .text()
            .await
            .map_err(|_| "could not read OpenRouter model metadata response".to_string())?;
        Self::from_json(&body)
            .map_err(|_| "OpenRouter model metadata response had an unsupported schema".to_string())
    }

    pub async fn load_if_openrouter(base_url: &str, api_key: Option<&str>) -> Option<Self> {
        if !is_openrouter_base_url(base_url) {
            return None;
        }
        match Self::fetch(base_url, api_key).await {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                eprintln!("{error}; OpenRouter capability fallback is unavailable");
                None
            }
        }
    }
}

pub fn is_openrouter_base_url(base_url: &str) -> bool {
    base_url.to_ascii_lowercase().contains("openrouter")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use tokio::net::TcpListener;

    #[test]
    fn parses_openrouter_modalities_and_supported_parameters() {
        let catalog = OpenRouterCatalog::from_json(
            r#"{
                "data": [
                    {
                        "id": "vendor/vision",
                        "architecture": {"input_modalities": ["text", "image"]},
                        "supported_parameters": ["temperature", "tools"]
                    },
                    {
                        "id": "vendor/text-only",
                        "architecture": {"input_modalities": ["text"]},
                        "supported_parameters": ["tools"]
                    },
                    {"id": "vendor/unknown"}
                ]
            }"#,
        )
        .unwrap();

        let vision = catalog.model("vendor/vision").unwrap();
        assert_eq!(
            vision
                .architecture
                .as_ref()
                .unwrap()
                .input_modalities
                .as_deref(),
            Some(["text".to_string(), "image".to_string()].as_slice())
        );
        assert_eq!(
            vision.supported_parameters.as_deref(),
            Some(["temperature".to_string(), "tools".to_string()].as_slice())
        );
        assert_eq!(vision.supports_image_input(), Some(true));
        assert_eq!(vision.supports_temperature(), Some(true));
        let text = catalog.model("vendor/text-only").unwrap();
        assert_eq!(text.supports_image_input(), Some(false));
        assert_eq!(text.supports_temperature(), Some(false));
        let unknown = catalog.model("vendor/unknown").unwrap();
        assert_eq!(unknown.supports_image_input(), None);
        assert_eq!(unknown.supports_temperature(), None);
        assert!(catalog.model("vendor/missing").is_none());
    }

    #[test]
    fn parses_optional_default_temperature_without_restructuring_model_data() {
        let catalog = OpenRouterCatalog::from_json(
            r#"{"data":[
                {"id":"vendor/custom","default_parameters":{"temperature":0.73,"other":true}},
                {"id":"vendor/zero","default_parameters":{"temperature":0}},
                {"id":"vendor/null","default_parameters":{"temperature":null}},
                {"id":"vendor/missing-default","default_parameters":{}},
                {"id":"vendor/missing-parameters"}
            ]}"#,
        )
        .unwrap();

        assert_eq!(
            catalog
                .model("vendor/custom")
                .unwrap()
                .default_temperature(),
            Some(0.73)
        );
        assert_eq!(
            catalog.model("vendor/zero").unwrap().default_temperature(),
            Some(0.0)
        );
        assert_eq!(
            catalog.model("vendor/null").unwrap().default_temperature(),
            None
        );
        assert_eq!(
            catalog
                .model("vendor/missing-default")
                .unwrap()
                .default_temperature(),
            None
        );
        assert_eq!(
            catalog
                .model("vendor/missing-parameters")
                .unwrap()
                .default_temperature(),
            None
        );
    }

    #[test]
    fn recognizes_openrouter_base_urls_case_insensitively() {
        assert!(is_openrouter_base_url("https://openrouter.ai/api/v1"));
        assert!(is_openrouter_base_url("https://OPENROUTER.ai/api/v1"));
        assert!(!is_openrouter_base_url("https://api.openai.com/v1"));
    }

    #[tokio::test]
    async fn fetches_partial_schema_from_configured_models_endpoint() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(request.starts_with("get /openrouter/v1/models http/1.1\r\n"));
            assert!(request.contains("authorization: bearer test-key\r\n"));
            let body = r#"{"data":[{"id":"vendor/vision","architecture":{"input_modalities":["text","image","future-modality"]},"supported_parameters":["temperature","future-parameter"],"default_parameters":{"temperature":0.73,"future_parameter":true},"unused":true}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            )
            .unwrap();
        });
        let catalog = OpenRouterCatalog::load_if_openrouter(
            &format!("http://{address}/openrouter/v1/"),
            Some("test-key"),
        )
        .await
        .unwrap();
        server.join().unwrap();
        let model = catalog.model("vendor/vision").unwrap();
        assert_eq!(model.supports_image_input(), Some(true));
        assert_eq!(model.supports_temperature(), Some(true));
        assert_eq!(model.default_temperature(), Some(0.73));
        assert_eq!(
            model
                .architecture
                .as_ref()
                .unwrap()
                .input_modalities
                .as_ref()
                .unwrap()[2],
            "future-modality"
        );
        assert_eq!(
            model.supported_parameters.as_ref().unwrap()[1],
            "future-parameter"
        );
    }

    #[tokio::test]
    async fn failed_metadata_request_returns_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);

        let error = OpenRouterCatalog::fetch(
            &format!("http://{address}/openrouter/v1"),
            Some("not-logged"),
        )
        .await
        .unwrap_err();
        assert!(error.contains("request failed"));
        assert!(!error.contains("not-logged"));
    }
}
