use super::{LiveProviderConfig, ProviderGeneration};
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Branch, BranchView, CancellationToken, Capabilities, DecisionProvider, DecisionRequest,
    DecisionResponse, ModelInfo, ModelRequest, ModelResponse, Provider, StreamCallback,
};
use std::sync::Arc;

pub(super) struct BoundProvider {
    pub(super) live: Arc<LiveProviderConfig>,
    pub(super) generation: Arc<ProviderGeneration>,
}

#[async_trait]
impl Branch for BoundProvider {
    fn routes(&self, model: &str) -> Vec<String> {
        self.generation.registry.routes(model)
    }

    fn view(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> BranchView {
        let prepared = || {
            let mut request = request.clone();
            self.live
                .prepare_images(&self.generation, &mut request)
                .map(|()| request)
        };
        match prepared() {
            Ok(request) => self.generation.registry.view(&request, count),
            Err(error) => BranchView {
                mapping: Err(error),
                estimate: prepared().map(|_| None),
            },
        }
    }

    async fn generate_branch(
        &self,
        mut request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        // Stateless fork dispatch must not advance the main session cursor.
        self.live.prepare_images(&self.generation, &mut request)?;
        self.generation
            .registry
            .generate_branch(request, cancellation)
            .await
    }
}

#[async_trait]
impl Provider for BoundProvider {
    fn branch(&self, model: &str) -> Option<&dyn Branch> {
        self.generation
            .registry
            .branch(model)
            .map(|_| self as &dyn Branch)
    }

    fn estimate_input_tokens(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> Result<Option<usize>> {
        let mut request = request.clone();
        self.live.prepare_images(&self.generation, &mut request)?;
        self.generation
            .registry
            .estimate_input_tokens(&request, count)
    }

    fn wire_shape(&self, request: &ModelRequest) -> Option<bubblepaw_core::WireShape> {
        let mut request = request.clone();
        self.live
            .prepare_images(&self.generation, &mut request)
            .ok()?;
        self.generation.registry.wire_shape(&request)
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.generation.registry.models()
    }

    fn capabilities(&self, model: &str) -> Capabilities {
        self.generation.registry.capabilities(model)
    }

    async fn generate(
        &self,
        mut request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.live.prepare_cursor(&self.generation, &mut request);
        self.live.prepare_images(&self.generation, &mut request)?;
        self.generation
            .registry
            .generate(request, on_text, cancellation)
            .await
    }

    async fn generate_decision(
        &self,
        mut request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        self.live.prepare_cursor(&self.generation, &mut request);
        self.live.prepare_images(&self.generation, &mut request)?;
        self.generation
            .registry
            .generate_decision(request, on_text, cancellation)
            .await
    }

    async fn close_session(&self, session_id: &str) -> Result<()> {
        self.live
            .session_generations
            .lock()
            .expect("provider session lock poisoned")
            .remove(session_id);
        self.live.resets.forget(session_id);
        self.generation.registry.close_session(session_id).await
    }
}

#[async_trait]
impl Branch for LiveProviderConfig {
    fn routes(&self, model: &str) -> Vec<String> {
        self.snapshot().registry.routes(model)
    }

    fn view(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> BranchView {
        let generation = self.snapshot();
        let prepared = || {
            let mut request = request.clone();
            self.prepare_images(&generation, &mut request)
                .map(|()| request)
        };
        match prepared() {
            Ok(request) => generation.registry.view(&request, count),
            Err(error) => BranchView {
                mapping: Err(error),
                estimate: prepared().map(|_| None),
            },
        }
    }

    async fn generate_branch(
        &self,
        mut request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let generation = self.snapshot();
        self.prepare_images(&generation, &mut request)?;
        generation
            .registry
            .generate_branch(request, cancellation)
            .await
    }
}

#[async_trait]
impl Provider for LiveProviderConfig {
    fn branch(&self, model: &str) -> Option<&dyn Branch> {
        self.snapshot()
            .registry
            .branch(model)
            .map(|_| self as &dyn Branch)
    }

    fn estimate_input_tokens(
        &self,
        request: &ModelRequest,
        count: &dyn Fn(&serde_json::Value) -> usize,
    ) -> Result<Option<usize>> {
        let generation = self.snapshot();
        let mut request = request.clone();
        self.prepare_images(&generation, &mut request)?;
        generation.registry.estimate_input_tokens(&request, count)
    }

    fn wire_shape(&self, request: &ModelRequest) -> Option<bubblepaw_core::WireShape> {
        let generation = self.snapshot();
        let mut request = request.clone();
        self.prepare_images(&generation, &mut request).ok()?;
        generation.registry.wire_shape(&request)
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.snapshot().registry.models()
    }

    fn capabilities(&self, model: &str) -> Capabilities {
        self.snapshot().registry.capabilities(model)
    }

    async fn generate(
        &self,
        mut request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let generation = self.snapshot();
        self.prepare_cursor(&generation, &mut request);
        self.prepare_images(&generation, &mut request)?;
        generation
            .registry
            .generate(request, on_text, cancellation)
            .await
    }

    async fn generate_decision(
        &self,
        mut request: ModelRequest,
        on_text: StreamCallback,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse> {
        let generation = self.snapshot();
        self.prepare_cursor(&generation, &mut request);
        self.prepare_images(&generation, &mut request)?;
        generation
            .registry
            .generate_decision(request, on_text, cancellation)
            .await
    }

    async fn close_session(&self, session_id: &str) -> Result<()> {
        self.session_generations
            .lock()
            .expect("provider session lock poisoned")
            .remove(session_id);
        self.resets.forget(session_id);
        let generation = self.snapshot();
        generation.registry.close_session(session_id).await
    }
}

#[async_trait]
impl DecisionProvider for LiveProviderConfig {
    async fn decide(
        &self,
        request: DecisionRequest,
        cancellation: CancellationToken,
    ) -> Result<DecisionResponse> {
        let generation = self.snapshot();
        generation.registry.decide(request, cancellation).await
    }
}
