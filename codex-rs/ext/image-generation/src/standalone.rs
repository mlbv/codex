//! Image generation for harnesses that call the Images API themselves.

use std::sync::Arc;

use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageResponse;
use codex_config::types::ImageGenerationSettings;
use codex_login::AuthManager;
use codex_model_provider::create_model_provider;

use crate::backend::CodexImagesBackend;
use crate::backend::ImageBackendError;
use crate::extension::images_available;

/// Image generation under one provider.
#[derive(Clone)]
pub struct StandaloneImages {
    backend: CodexImagesBackend,
}

impl StandaloneImages {
    /// `None` when the settings' provider has no Images API.
    pub fn new(
        settings: ImageGenerationSettings,
        auth_manager: Arc<AuthManager>,
        originator: Option<String>,
    ) -> Option<Self> {
        images_available(&settings).then(|| Self {
            backend: CodexImagesBackend::new(
                create_model_provider(settings.provider, Some(auth_manager)),
                settings.http_client_factory,
                originator,
            ),
        })
    }

    pub async fn generate(
        &self,
        request: ImageGenerationRequest,
        turn_id: &str,
        turn_metadata: Option<&str>,
    ) -> Result<(ImageResponse, Option<String>), ImageBackendError> {
        self.backend.generate(request, turn_id, turn_metadata).await
    }

    pub async fn edit(
        &self,
        request: ImageEditRequest,
        turn_id: &str,
        turn_metadata: Option<&str>,
    ) -> Result<(ImageResponse, Option<String>), ImageBackendError> {
        self.backend.edit(request, turn_id, turn_metadata).await
    }
}
