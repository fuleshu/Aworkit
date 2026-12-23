//! Model routes and their adapter authority for each prepared workflow pass.
use super::*;
use crate::runtime::graph_pass::CompiledModelBindingV1;
use aworkit_capability_host::{ModelEventV1, ModelRequestV1, ProviderError};

impl StoredProviderBindingV1 {
    /// Captures all dispatch settings and the credential reference as one route.
    pub(super) fn from_request(
        request: &WorkflowExecutionRequestV1,
    ) -> Result<(Self, Option<StoredSecretBindingV1>), WorkflowPipelineError> {
        let provider = &request.provider;
        let secret = provider
            .credential
            .as_ref()
            .map(StoredSecretBindingV1::from_metadata)
            .transpose()?;
        Ok((
            Self {
                kind: provider.kind.clone(),
                base_url: provider.base_url.clone(),
                model: provider.model.clone(),
                model_id: provider.model_id.clone(),
                parameters: request.model_parameters.clone(),
                model_context: request.model_context.clone(),
                request_timeout_seconds: provider.request_timeout_seconds,
                maximum_tool_output_bytes: provider.maximum_tool_output_bytes,
            },
            secret,
        ))
    }

    /// Model capabilities for the acting route and any auxiliary summary route.
    pub(super) fn capability_bindings(
        &self,
        primary: ProviderProtocolV1,
        descriptors: &BTreeMap<ProviderProtocolV1, CapabilityDescriptor>,
    ) -> Result<Vec<CapabilityBindingV1>, WorkflowPipelineError> {
        let metadata: crate::runtime::compaction::Metadata =
            serde_json::from_value(self.model_context.clone()).map_err(json_error)?;
        let mut protocols = vec![primary];
        if let Some(target) = metadata.summary_target {
            let summary = ProviderProtocolV1::parse(&target.provider.kind)?;
            if summary != primary {
                protocols.push(summary);
            }
        }
        protocols
            .into_iter()
            .map(|protocol| {
                let descriptor = descriptors
                    .get(&protocol)
                    .ok_or(WorkflowPipelineError::IncompleteEvidence)?;
                Ok(CapabilityBindingV1 {
                    capability_id: stable(protocol.capability_id())?,
                    adapter_id: stable(protocol.adapter_id())?,
                    adapter_version: descriptor.version.clone(),
                    descriptor_hash: descriptor.version_hash.clone(),
                    extension: None,
                    required_isolation_profile: descriptor.required_isolation.clone(),
                    enabled: true,
                    compatible: true,
                    approval: ApprovalRequirement::Never,
                    allowed_node_types: vec!["agent".to_owned(), "model_call".to_owned()],
                })
            })
            .collect()
    }
}

/// Validates the transport for a fresh pass independently of the Run's budget.
pub(super) fn validate_provider_binding(
    provider: &WorkflowProviderBindingV1,
    protocol: ProviderProtocolV1,
    descriptor: &CapabilityDescriptor,
) -> Result<(), WorkflowPipelineError> {
    if provider.request_timeout_seconds == 0
        || provider.request_timeout_seconds > MAXIMUM_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1
        || !(1024..=512 * 1024).contains(&provider.maximum_tool_output_bytes)
    {
        return Err(WorkflowPipelineError::InvalidInput(
            "workflow provider limits do not match the supported transport bounds".to_owned(),
        ));
    }
    if descriptor.capability_id != protocol.capability_id() {
        return Err(WorkflowPipelineError::IncompleteEvidence);
    }
    match protocol {
        ProviderProtocolV1::OpenAiCompatible | ProviderProtocolV1::XiaomiMiMo => {
            OpenAiCompatibleProviderConfig::new(
                protocol.capability_id(),
                descriptor.version_hash.clone(),
                &provider.base_url,
                provider.model.clone(),
                None,
                OpenAiCompatibleLimitsV1::default(),
            )
            .map_err(|error| WorkflowPipelineError::InvalidInput(error.to_string()))?;
        }
        ProviderProtocolV1::Anthropic => {
            AnthropicMessagesProviderConfig::new(
                protocol.capability_id(),
                descriptor.version_hash.clone(),
                &provider.base_url,
                provider.model.clone(),
                None,
                AnthropicMessagesLimitsV1::default(),
            )
            .map_err(|error| WorkflowPipelineError::InvalidInput(error.to_string()))?;
        }
        ProviderProtocolV1::Gemini => {
            GoogleGeminiProviderConfig::new(
                protocol.capability_id(),
                descriptor.version_hash.clone(),
                &provider.base_url,
                provider.model.clone(),
                None,
                GoogleGeminiLimitsV1::default(),
            )
            .map_err(|error| WorkflowPipelineError::InvalidInput(error.to_string()))?;
        }
    }
    Ok(())
}

/// Updates the per-pass route and broker authority while retaining the original
/// Run snapshot as evidence. The same request ID replays its prepared record.
pub(super) fn adopt_current_model(
    saved: &mut PreparedExecutionRecordV1,
    request: &WorkflowExecutionRequestV1,
    descriptors: &BTreeMap<ProviderProtocolV1, CapabilityDescriptor>,
) -> Result<(), WorkflowPipelineError> {
    let protocol = ProviderProtocolV1::parse(&request.provider.kind)?;
    let descriptor = descriptors
        .get(&protocol)
        .ok_or(WorkflowPipelineError::IncompleteEvidence)?;
    validate_provider_binding(&request.provider, protocol, descriptor)?;
    let (provider, secret) = StoredProviderBindingV1::from_request(request)?;
    let stored_bindings =
        stored_model_bindings(request, &provider, secret.as_ref(), descriptors)?;
    let model_bindings = route_capability_bindings(
        &provider,
        protocol,
        &stored_bindings,
        descriptors,
    )?;
    let capability_id = stable(protocol.capability_id())?;

    let manifest = &mut saved.manifest;
    manifest.capability_bindings.retain(|binding| {
        !ProviderProtocolV1::ALL
            .iter()
            .any(|protocol| binding.capability_id.as_str() == protocol.capability_id())
    });
    manifest.capability_bindings.extend(model_bindings);
    manifest.capability_bindings.sort_by(|left, right| {
        left.capability_id
            .as_str()
            .cmp(right.capability_id.as_str())
    });
    manifest.manifest_hash = canonical_digest(&manifest.capability_bindings)?;
    manifest.manifest_id = stable(&format!("manifest.{}", &manifest.manifest_hash[..32]))?;
    manifest.summary = format!(
        "{} exact capability binding(s); {} require per-invocation approval",
        manifest.capability_bindings.len(),
        manifest
            .capability_bindings
            .iter()
            .filter(|binding| binding.approval == ApprovalRequirement::PerInvocation)
            .count()
    );

    saved.provider = provider;
    saved.secret = secret;
    saved.model_bindings = stored_bindings;
    saved.worker_proposal.capability_ref = capability_id.clone();
    saved.worker_proposal.authority_manifest_ref = manifest.manifest_id.clone();
    saved.broker_proposal.capability_id = capability_id;
    Ok(())
}

/// Freezes every distinct tier route in a request against the capability
/// descriptors, assigning a unique engine binding id to each distinct route.
/// The primary route keeps the protocol's capability id so single-route
/// behaviour and compatibility records stay unchanged.
pub(super) fn stored_model_bindings(
    request: &WorkflowExecutionRequestV1,
    primary_provider: &StoredProviderBindingV1,
    primary_secret: Option<&StoredSecretBindingV1>,
    descriptors: &BTreeMap<ProviderProtocolV1, CapabilityDescriptor>,
) -> Result<BTreeMap<String, StoredModelBindingV1>, WorkflowPipelineError> {
    if request.model_bindings.is_empty() {
        return Ok(BTreeMap::new());
    }
    let primary_protocol = ProviderProtocolV1::parse(&request.provider.kind)?;
    let primary_descriptor = descriptors
        .get(&primary_protocol)
        .ok_or(WorkflowPipelineError::IncompleteEvidence)?;
    let mut bindings = BTreeMap::new();
    for (tier_id, route) in &request.model_bindings {
        let protocol = ProviderProtocolV1::parse(&route.provider.kind)?;
        let descriptor = descriptors
            .get(&protocol)
            .ok_or(WorkflowPipelineError::IncompleteEvidence)?;
        validate_provider_binding(&route.provider, protocol, descriptor)?;
        let secret = route
            .provider
            .credential
            .as_ref()
            .map(StoredSecretBindingV1::from_metadata)
            .transpose()?;
        let provider = StoredProviderBindingV1 {
            kind: route.provider.kind.clone(),
            base_url: route.provider.base_url.clone(),
            model: route.provider.model.clone(),
            model_id: route.provider.model_id.clone(),
            parameters: route.model_parameters.clone(),
            model_context: route.model_context.clone(),
            request_timeout_seconds: route.provider.request_timeout_seconds,
            maximum_tool_output_bytes: route.provider.maximum_tool_output_bytes,
        };
        let (binding_id, version_hash) = if provider == *primary_provider
            && secret.as_ref() == primary_secret
        {
            (
                primary_descriptor.capability_id.clone(),
                primary_descriptor.version_hash.clone(),
            )
        } else {
            let identity = json!({
                "provider": provider,
                "secret": secret.as_ref().map(|secret| (
                    secret.opaque_ref.to_string(),
                    secret.revision,
                )),
            });
            let hash = super::digest_hex(&canonical_hash(&identity)?);
            (
                format!("{}.{}", protocol.capability_id(), &hash[..16]),
                descriptor.version_hash.clone(),
            )
        };
        bindings.insert(
            tier_id.clone(),
            StoredModelBindingV1 {
                binding_id,
                version_hash,
                provider,
                secret,
            },
        );
    }
    Ok(bindings)
}

/// Capability bindings for the primary route and every auxiliary route in the
/// graph, including each route's frozen compaction summary protocol.
pub(super) fn route_capability_bindings(
    primary_provider: &StoredProviderBindingV1,
    primary_protocol: ProviderProtocolV1,
    bindings: &BTreeMap<String, StoredModelBindingV1>,
    descriptors: &BTreeMap<ProviderProtocolV1, CapabilityDescriptor>,
) -> Result<Vec<CapabilityBindingV1>, WorkflowPipelineError> {
    let mut routes = vec![primary_provider.capability_bindings(primary_protocol, descriptors)?];
    for binding in bindings.values() {
        let protocol = ProviderProtocolV1::parse(&binding.provider.kind)?;
        routes.push(binding.provider.capability_bindings(protocol, descriptors)?);
    }
    let mut merged = Vec::new();
    for binding in routes.into_iter().flatten() {
        if !merged
            .iter()
            .any(|existing: &CapabilityBindingV1| existing.capability_id == binding.capability_id)
        {
            merged.push(binding);
        }
    }
    Ok(merged)
}

impl StoredSecretBindingV1 {
    pub(super) fn identity_key(&self) -> (String, u64) {
        (self.opaque_ref.to_string(), self.revision)
    }
}

pub(super) struct RuntimeModelRouteV1 {
    pub binding_id: String,
    pub version_hash: String,
    pub provider: StoredProviderBindingV1,
    pub secret: Option<StoredSecretBindingV1>,
}

impl PreparedExecutionRecordV1 {
    pub(super) fn unique_secrets(&self) -> Vec<StoredSecretBindingV1> {
        let mut unique = BTreeMap::new();
        if let Some(secret) = &self.secret {
            unique.insert(secret.identity_key(), secret.clone());
        }
        for binding in self.model_bindings.values() {
            if let Some(secret) = &binding.secret {
                unique.insert(secret.identity_key(), secret.clone());
            }
        }
        unique.into_values().collect()
    }

    pub(super) fn expected_lease_ids(
        &self,
        invocation_id: &StableId,
    ) -> Result<BTreeSet<StableId>, WorkflowPipelineError> {
        self.unique_secrets()
            .iter()
            .map(|secret| super::lease_id(invocation_id, secret))
            .collect()
    }

    pub(super) fn lease_ids_match(
        &self,
        invocation_id: &StableId,
        lease_ids: &[StableId],
    ) -> Result<bool, WorkflowPipelineError> {
        let expected = self.expected_lease_ids(invocation_id)?;
        let provided: BTreeSet<StableId> = lease_ids.iter().cloned().collect();
        Ok(provided == expected && provided.len() == lease_ids.len())
    }

    pub(super) fn compiled_model_bindings(
        &self,
    ) -> BTreeMap<String, CompiledModelBindingV1> {
        self.model_bindings
            .iter()
            .map(|(tier_id, binding)| {
                (
                    tier_id.clone(),
                    CompiledModelBindingV1 {
                        binding_id: binding.binding_id.clone(),
                        version_hash: binding.version_hash.clone(),
                    },
                )
            })
            .collect()
    }

    pub(super) fn runtime_model_routes(
        &self,
        primary_descriptor: &CapabilityDescriptor,
    ) -> Vec<RuntimeModelRouteV1> {
        let mut routes = BTreeMap::new();
        for binding in self.model_bindings.values() {
            routes
                .entry(binding.binding_id.clone())
                .or_insert_with(|| RuntimeModelRouteV1 {
                    binding_id: binding.binding_id.clone(),
                    version_hash: binding.version_hash.clone(),
                    provider: binding.provider.clone(),
                    secret: binding.secret.clone(),
                });
        }
        let primary = routes.remove(primary_descriptor.capability_id.as_str()).unwrap_or(
            RuntimeModelRouteV1 {
                binding_id: primary_descriptor.capability_id.clone(),
                version_hash: primary_descriptor.version_hash.clone(),
                provider: self.provider.clone(),
                secret: self.secret.clone(),
            },
        );
        let mut ordered = vec![primary];
        ordered.extend(routes.into_values());
        ordered
    }
}

pub(super) fn redact_materialized_error(
    materialized: &[SecretMaterializationV1],
    error: &str,
) -> String {
    let redacted = materialized.iter().fold(error.to_owned(), |current, secret| {
        secret.redactor().redact(&current)
    });
    super::truncate_utf8(redacted, super::MAXIMUM_ERROR_BYTES)
}

/// Gives one adapter engine the unique route binding identity the gateway
/// selects by, without changing the protocol capability id the factory and
/// authority descriptor validate.
struct RouteBoundProviderV1 {
    inner: Box<dyn ProviderEnginePortV1>,
    binding_id: String,
    version_hash: String,
}

impl ProviderEnginePortV1 for RouteBoundProviderV1 {
    fn binding_id(&self) -> &str {
        &self.binding_id
    }

    fn version_hash(&self) -> &str {
        &self.version_hash
    }

    fn execute(
        &self,
        request: &ModelRequestV1,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<aworkit_capability_host::ProviderAcceptanceV1, ProviderError> {
        self.inner.execute(request, emit)
    }

    fn execute_cancellable(
        &self,
        request: &ModelRequestV1,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<aworkit_capability_host::ProviderAcceptanceV1, ProviderError> {
        self.inner.execute_cancellable(request, cancellation, emit)
    }

    fn execute_tool_turn_cancellable(
        &self,
        request: &aworkit_capability_host::ModelToolRequestV1,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(aworkit_capability_host::ModelToolEventV1) -> Result<(), ProviderError>,
    ) -> Result<aworkit_capability_host::ProviderAcceptanceV1, ProviderError> {
        self.inner
            .execute_tool_turn_cancellable(request, cancellation, emit)
    }
}

/// Materializes each distinct route credential and builds one gateway holding
/// every model engine the pass can dispatch to. The primary route keeps the
/// frozen compaction summary provider; secondary routes use their own
/// provider/model/credential while sharing the same authority.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_model_gateway(
    prepared: &PreparedExecutionRecordV1,
    primary_descriptor: &CapabilityDescriptor,
    primary_protocol: ProviderProtocolV1,
    lease_ids: &[StableId],
    invocation_id: &StableId,
    run_id: &StableId,
    factory: Arc<dyn ProviderFactoryV1>,
    lease_authority: Arc<PipelineLeaseAuthority>,
    images: super::super::images::ChatImageStore,
    observer: Arc<super::ModelRunEventObserver>,
) -> Result<Arc<FrozenModelGateway>, WorkflowPipelineError> {
    let materializer = SecretMaterializer::new(CoreSecretLeaseClient {
        authority: lease_authority.clone(),
    });
    let mut secret_keys = BTreeMap::new();
    let mut materialized = Vec::new();
    for secret in prepared.unique_secrets() {
        let lease = super::lease_id(invocation_id, &secret)?;
        if !lease_ids.contains(&lease) {
            return Err(WorkflowPipelineError::IncompleteEvidence);
        }
        let materialization = materializer
            .materialize(&SecretMaterializationPlanV1 {
                decision_id: invocation_id.clone(),
                invocation_id: invocation_id.clone(),
                host_generation: lease_authority.generation,
                lease: SecretLeaseHandleV1 { lease_id: lease },
                fields: vec![SecretFieldPlanV1 {
                    field: API_KEY_FIELD.to_owned(),
                    target: InjectionTargetV1::Header(primary_protocol.api_key_header().to_owned()),
                }],
            })
            .map_err(|error| {
                WorkflowPipelineError::Store(format!(
                    "credential lease materialization failed: {error}"
                ))
            })?;
        let bytes = materialization.value(API_KEY_FIELD).ok_or_else(|| {
            WorkflowPipelineError::Store("credential API-key field is missing".to_owned())
        })?;
        let api_key = String::from_utf8(bytes.to_vec()).map_err(|_| {
            WorkflowPipelineError::Store(
                "credential API-key field is not valid UTF-8".to_owned(),
            )
        })?;
        secret_keys.insert(secret.identity_key(), Zeroizing::new(api_key));
        materialized.push(materialization);
    }

    let mut engines = Vec::new();
    for route in prepared.runtime_model_routes(primary_descriptor) {
        let protocol = ProviderProtocolV1::parse(&route.provider.kind)?;
        let mut descriptor = if route.binding_id == primary_descriptor.capability_id {
            primary_descriptor.clone()
        } else {
            super::model_descriptor(protocol)?
        };
        // The adapter factory checks the protocol capability id, while the
        // gateway selects a route by its unique binding id. Keep the descriptor
        // honest for the factory and let the wrapper carry route identity.
        descriptor.version_hash = route.version_hash.clone();
        let api_key = route
            .secret
            .as_ref()
            .and_then(|secret| secret_keys.get(&secret.identity_key()).cloned());
        let engine = factory
            .create(&descriptor, &route.provider, api_key)
            .map_err(|error| {
                WorkflowPipelineError::Store(redact_materialized_error(&materialized, &error))
            })?;
        let engine: Box<dyn ProviderEnginePortV1> = Box::new(RouteBoundProviderV1 {
            inner: engine,
            binding_id: route.binding_id.clone(),
            version_hash: route.version_hash.clone(),
        });
        if route.binding_id == primary_descriptor.capability_id {
            engines.extend(
                compaction_provider::providers(
                    engine,
                    &route.provider.model_context,
                    factory.clone(),
                    lease_authority.clone(),
                    invocation_id.clone(),
                    run_id.clone(),
                )
                .map_err(WorkflowPipelineError::InvalidInput)?,
            );
        } else {
            engines.push(engine);
        }
    }
    let gateway = FrozenModelGateway::new(engines)
        .with_image_resolver(Arc::new(images))
        .with_image_dispatch(
            super::super::compaction::image_dispatch(&prepared.provider.model_context)
                .map_err(WorkflowPipelineError::InvalidInput)?,
        )
        .with_observer(observer);
    Ok(Arc::new(gateway))
}
