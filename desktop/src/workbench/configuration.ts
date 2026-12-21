import { findNativeTool, nativeTools } from "./toolRegistry";
import { z } from "zod";

const stableIdSchema = z
  .string()
  .trim()
  .min(1)
  .max(256)
  .refine((value) => !/[\u0000-\u001f\u007f]/u.test(value), {
    message: "Identifiers cannot contain control characters.",
  });

const credentialBindingSchema = z
  .object({
    name: stableIdSchema,
    credentialRef: stableIdSchema,
    field: stableIdSchema,
  })
  .strict();

type CredentialBindingConfiguration = z.infer<
  typeof credentialBindingSchema
>;

export const modelTargetSchema = z
  .object({ providerId: stableIdSchema, modelId: stableIdSchema })
  .strict();

export const DEFAULT_PROVIDER_REQUEST_TIMEOUT_SECONDS = 300;
export const MAXIMUM_PROVIDER_REQUEST_TIMEOUT_SECONDS = 3_600;
export const DEFAULT_MAXIMUM_TOOL_OUTPUT_BYTES = 65_536;
export const MINIMUM_MAXIMUM_TOOL_OUTPUT_BYTES = 1_024;
export const MAXIMUM_MAXIMUM_TOOL_OUTPUT_BYTES = 524_288;

const providerRuntimeConfigurationSchema = z
  .object({
    requestTimeoutSeconds: z
      .number()
      .int()
      .min(1)
      .max(MAXIMUM_PROVIDER_REQUEST_TIMEOUT_SECONDS)
      .optional(),
    maximumToolOutputBytes: z
      .number()
      .int()
      .min(MINIMUM_MAXIMUM_TOOL_OUTPUT_BYTES)
      .max(MAXIMUM_MAXIMUM_TOOL_OUTPUT_BYTES)
      .optional(),
  })
  // Preserve older provider metadata so Settings can render it and let the
  // user remove it. The native runtime still rejects every unconsumed field.
  .catchall(z.unknown());

export const modelConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    remoteId: z.string().trim().min(1).max(512),
    enabled: z.boolean(),
    contextWindow: z.number().int().positive().nullable().optional(),
    compaction: z.record(z.string(), z.unknown()).nullable().optional(),
    maxOutputTokens: z.number().int().positive().nullable().optional(),
    // Optional per-model pricing, in US dollars per one million tokens. An
    // absent price stays absent: only a complete pair prices a model, and a
    // model without one is reported unpriced instead of free.
    inputUsdPerMillion: z.number().finite().nonnegative().nullable().optional(),
    outputUsdPerMillion: z.number().finite().nonnegative().nullable().optional(),
    capabilities: z.array(stableIdSchema),
    parameters: z.record(z.string(), z.unknown()),
  })
  .strict();

export const providerConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    kind: stableIdSchema,
    baseUrl: z.string().trim().min(1).max(4096),
    enabled: z.boolean(),
    credentialRef: stableIdSchema.nullable().optional(),
    models: z.array(modelConfigurationSchema),
    configuration: providerRuntimeConfigurationSchema,
  })
  .strict();

const modelTierResolutionSchema = z.discriminatedUnion("strategy", [
  z.object({ strategy: z.literal("unconfigured") }).strict(),
  z
    .object({ strategy: z.literal("exact"), target: modelTargetSchema })
    .strict(),
  z
    .object({
      strategy: z.literal("fallback"),
      targets: z.array(modelTargetSchema).min(2),
    })
    .strict(),
  z
    .object({
      strategy: z.literal("policy"),
      candidates: z.array(modelTargetSchema).min(1),
      preference: z.enum(["quality", "latency", "cost"]),
    })
    .strict(),
]);

export const modelTierConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    kind: z.enum(["standard", "custom"]),
    resolution: modelTierResolutionSchema,
  })
  .strict();

export const credentialMetadataConfigurationSchema = z
  .object({
    credentialRef: stableIdSchema,
    label: z.string().trim().min(1).max(256),
    kind: stableIdSchema,
    fieldNames: z.array(stableIdSchema),
    revision: z.number().int().positive(),
    boundProviderId: stableIdSchema.nullable().optional(),
    boundEndpoint: z.string().max(4096).nullable().optional(),
  })
  .strict();

/**
 * Tool configuration fields a newer build added to an already persisted
 * contract. Documents written before the field existed stay readable: the
 * trusted core accepts the older shape and only newly frozen Runs acquire the
 * new contract, so the editor must accept it too. A field that is present is
 * still validated against the installed adapter below.
 */
const OPTIONAL_TOOL_CONFIGURATION_KEYS: Readonly<Record<string, readonly string[]>> = {
  "tool.web_fetch": ["renderWhenNeeded"],
  "tool.web_extract": ["renderWhenNeeded"],
  "tool.subagent": ["inheritParentTools", "maximumDepth", "maximumChildren", "runInBackground"],
};

const BUILT_IN_TOOL_CONFIGURATION_KEYS: Readonly<Record<string, readonly string[]>> =
  Object.fromEntries(nativeTools.map(tool => [tool.id, Object.keys(tool.configuration).filter(key => !(OPTIONAL_TOOL_CONFIGURATION_KEYS[tool.id] ?? []).includes(key))]));

export const toolOptionsSchema = z.object({
  instructions: z.string().refine(value => new TextEncoder().encode(value).length <= 32768 && !value.includes("\0"), "Instructions must be at most 32 KiB and contain no NUL characters.").optional(),
  executable: z.string().min(1).max(4096).refine(runtimePathIsAbsolute, "Use an absolute executable path.").optional(),
  approvalMode: z.enum(["ask_for_approval", "approve_for_me", "full_access"]).optional(),
  autoApprove: z.boolean().optional(),
}).strict();
export type ToolOptions = z.infer<typeof toolOptionsSchema>;

export const mcpToolConfigurationSchema = z.object({
  name: z.string().min(1).max(256),
  description: z.string().max(32768),
  inputSchema: z.record(z.string(), z.unknown()),
  annotations: z.object({ readOnlyHint: z.boolean().optional(), destructiveHint: z.boolean().optional() }).strict().optional(),
  enabled: z.boolean(),
  options: toolOptionsSchema.optional(),
}).strict();
export type McpToolConfiguration = z.infer<typeof mcpToolConfigurationSchema>;

export const builtInToolConfigurationSchema = z
  .object({
    options: toolOptionsSchema.optional(),
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    enabled: z.boolean(),
    requiresProject: z.boolean(),
    credentialBindings: z.array(credentialBindingSchema),
    configuration: z.record(z.string(), z.unknown()),
  })
  .strict()
  .superRefine((tool, context) => {
    const manifest = findNativeTool(tool.id);
    if (tool.options?.executable !== undefined && manifest?.execution !== "shell" && manifest?.execution !== "python")
      context.addIssue({ code: "custom", path: ["options", "executable"], message: "This tool uses a native executor; it does not launch a configurable program." });
    const baseExpected = BUILT_IN_TOOL_CONFIGURATION_KEYS[tool.id];
    if (baseExpected === undefined) return;
    const isWebExtraction = tool.id === "tool.web_fetch" || tool.id === "tool.web_extract";
    const expected = [
      ...baseExpected,
      ...(OPTIONAL_TOOL_CONFIGURATION_KEYS[tool.id] ?? []).filter(
        (key) => tool.configuration[key] !== undefined,
      ),
    ];
    const actual = Object.keys(tool.configuration).sort();
    if (
      actual.length !== expected.length ||
      actual.some((key, index) => key !== [...expected].sort()[index])
    )
      context.addIssue({
        code: z.ZodIssueCode.custom,
        path: ["configuration"],
        message:
          "Configuration must contain exactly the installed adapter fields.",
      });
    const value = tool.configuration;
    const validImplementedContract =
      tool.id === "tool.files.read"
        ? tool.requiresProject === manifest?.requiresProject &&
          value.authorityMode === "project_files" &&
          value.effect === "read" &&
          typeof value.maximumBytes === "number" &&
          Number.isInteger(value.maximumBytes) &&
          value.maximumBytes >= 1 &&
          value.maximumBytes <= 262_144
        : tool.id === "tool.files.search"
          ? tool.requiresProject === manifest?.requiresProject &&
            value.authorityMode === "project_files" &&
            value.effect === "search" &&
            typeof value.maximumResults === "number" &&
            Number.isInteger(value.maximumResults) &&
            value.maximumResults >= 1 &&
            value.maximumResults <= 512
          : tool.id === "tool.web_search"
            ? webSearchConfigurationIsValid(tool)
            : isWebExtraction
              ? tool.requiresProject === false &&
                (value.renderWhenNeeded === undefined || typeof value.renderWhenNeeded === "boolean") &&
                typeof value.maximumDownloadBytes === "number" && Number.isInteger(value.maximumDownloadBytes) && value.maximumDownloadBytes >= 1 && value.maximumDownloadBytes <= 8_388_608 &&
                typeof value.maximumExtractBytes === "number" && Number.isInteger(value.maximumExtractBytes) && value.maximumExtractBytes >= 1 && value.maximumExtractBytes <= 32_768
              : tool.id === "tool.subagent"
                ? subagentConfigurationIsValid(tool)
                : true;
    if (!validImplementedContract)
      context.addIssue({
        code: z.ZodIssueCode.custom,
        path: ["configuration"],
        message:
          "Configuration exceeds or contradicts the installed persistence-safe adapter contract.",
      });
  });

/**
 * The trusted core keeps the pre-upgrade subagent contract readable and freezes
 * the inherited-tool contract only for new Chats. An explicit false is never
 * persisted: the installed adapter always inherits the parent's selected tools.
 */
function subagentConfigurationIsValid(tool: {
  readonly configuration: Readonly<Record<string, unknown>>;
}): boolean {
  const inheritParentTools = tool.configuration.inheritParentTools;
  const runInBackground = tool.configuration.runInBackground;
  return (
    (inheritParentTools === undefined || inheritParentTools === true) &&
    (runInBackground === undefined || typeof runInBackground === "boolean")
  );
}

function webSearchConfigurationIsValid(tool: {
  readonly requiresProject: boolean;
  readonly credentialBindings: readonly CredentialBindingConfiguration[];
  readonly configuration: Readonly<Record<string, unknown>>;
}): boolean {
  const value = tool.configuration;
  const backend = value.backend;
  const validBackend =
    backend === "automatic" ||
    backend === "keyless" ||
    backend === "duckduckgo" ||
    backend === "searxng" ||
    backend === "exa" ||
    backend === "parallel" ||
    backend === "firecrawl" ||
    backend === "tavily" ||
    backend === "brave" ||
    backend === "keenable" ||
    backend === "xai" ||
    backend === "deepseek";
  const credentialBackend = value.credentialBackend;
  const validCredentialBackend =
    credentialBackend === "exa" ||
    credentialBackend === "parallel" ||
    credentialBackend === "firecrawl" ||
    credentialBackend === "tavily" ||
    credentialBackend === "brave" ||
    credentialBackend === "keenable" ||
    credentialBackend === "xai" ||
    credentialBackend === "deepseek";
  const providerTier = value.providerTier;
  const validProviderTier =
    providerTier === "automatic" || providerTier === "free" || providerTier === "paid";
  const integerIn = (candidate: unknown, minimum: number, maximum: number) =>
    typeof candidate === "number" &&
    Number.isInteger(candidate) &&
    candidate >= minimum &&
    candidate <= maximum;
  const validEndpoint = (candidate: unknown, allowLoopbackHttp: boolean) => {
    if (typeof candidate !== "string") return false;
    if (candidate.trim() === "") return true;
    try {
      const parsed = new URL(candidate);
      const loopback =
        parsed.hostname === "localhost" ||
        parsed.hostname === "127.0.0.1" ||
        parsed.hostname === "[::1]";
      return (
        parsed.username === "" &&
        parsed.password === "" &&
        parsed.search === "" &&
        parsed.hash === "" &&
        (parsed.protocol === "https:" ||
          (allowLoopbackHttp && parsed.protocol === "http:" && loopback))
      );
    } catch {
      return false;
    }
  };
  const validDomains = (candidate: unknown) =>
    Array.isArray(candidate) &&
    candidate.length <= 5 &&
    candidate.every(
      (domain) =>
        typeof domain === "string" &&
        domain.length >= 1 &&
        domain.length <= 253 &&
        domain.split(".").every(
          (label) =>
            label.length >= 1 &&
            label.length <= 63 &&
            !label.startsWith("-") &&
            !label.endsWith("-") &&
            /^[a-zA-Z0-9-]+$/u.test(label),
        ),
    );
  const dualTierBackend =
    backend === "exa" ||
    backend === "parallel" ||
    backend === "firecrawl" ||
    backend === "tavily" ||
    backend === "keenable";
  const requiresKey =
    backend === "brave" ||
    backend === "xai" ||
    backend === "deepseek" ||
    (dualTierBackend && providerTier === "paid");
  const forbidsKey =
    backend === "keyless" ||
    backend === "duckduckgo" ||
    backend === "searxng" ||
    (dualTierBackend && providerTier === "free");
  const credentialsValid =
    tool.credentialBindings.length <= 1 &&
    tool.credentialBindings.every(({ name }) => name === "api_key") &&
    (!requiresKey || tool.credentialBindings.length === 1) &&
    (!forbidsKey || tool.credentialBindings.length === 0);
  return (
    tool.requiresProject === false &&
    validBackend &&
    validCredentialBackend &&
    validProviderTier &&
    (backend !== "automatic" || providerTier === "automatic") &&
    (!(backend === "keyless" || backend === "duckduckgo" || backend === "searxng") ||
      providerTier === "automatic") &&
    (!(backend === "brave" || backend === "xai" || backend === "deepseek") ||
      providerTier !== "free") &&
    credentialsValid &&
    integerIn(value.maximumResults, 1, 100) &&
    integerIn(value.requestTimeoutSeconds, 5, 120) &&
    integerIn(value.maximumRetries, 0, 3) &&
    typeof value.keylessFallback === "boolean" &&
    typeof value.keylessRescue === "boolean" &&
    (!value.keylessRescue || value.keylessFallback === true) &&
    typeof value.cacheEnabled === "boolean" &&
    integerIn(value.cacheTtlMinutes, 1, 1_440) &&
    typeof value.freshnessValidation === "boolean" &&
    integerIn(value.freshnessMaximumAgeDays, 1, 365) &&
    typeof value.freshnessBypassCache === "boolean" &&
    validEndpoint(value.searxngBaseUrl, true) &&
    validEndpoint(value.providerBaseUrl, true) &&
    validEndpoint(value.deepseekBaseUrl, false) &&
    (backend !== "searxng" ||
      (typeof value.searxngBaseUrl === "string" &&
        value.searxngBaseUrl.trim() !== "")) &&
    (backend !== "deepseek" ||
      (typeof value.deepseekBaseUrl === "string" &&
        value.deepseekBaseUrl.trim() !== "")) &&
    (value.parallelSearchMode === "fast" ||
      value.parallelSearchMode === "one-shot" ||
      value.parallelSearchMode === "agentic") &&
    typeof value.xaiModel === "string" &&
    value.xaiModel.trim().length >= 1 &&
    value.xaiModel.length <= 256 &&
    validDomains(value.xaiAllowedDomains) &&
    validDomains(value.xaiExcludedDomains) &&
    !(
      (value.xaiAllowedDomains as unknown[]).length > 0 &&
      (value.xaiExcludedDomains as unknown[]).length > 0
    ) &&
    typeof value.deepseekModel === "string" &&
    value.deepseekModel.trim().length >= 1 &&
    value.deepseekModel.length <= 256 &&
    integerIn(value.deepseekMaximumOutputTokens, 256, 16_384)
  );
}

export const extensionConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    version: z.string().trim().min(1).max(256),
    status: z.enum(["discovered", "installed", "incompatible"]),
    enabled: z.boolean(),
    trustAccepted: z.boolean(),
    manifestPath: z.string().trim().min(1).max(4096),
    entryPoint: z.string().max(4096).nullable().optional(),
    contentHash: z.string().max(256).nullable().optional(),
    compatibility: z.string().max(512).nullable().optional(),
    provenance: z.string().max(2048).nullable().optional(),
    configuration: z.record(z.string(), z.unknown()),
  })
  .strict();

const namedTransportValueSchema = z
  .object({ name: stableIdSchema, credentialRef: stableIdSchema, field: stableIdSchema })
  .strict();

export const connectionConfigurationSchema = z.discriminatedUnion("transport", [
  z
    .object({
      transport: z.literal("http"),
      url: z.string().trim().min(1).max(4096),
      headers: z.array(namedTransportValueSchema),
    })
    .strict(),
  z
    .object({
      transport: z.literal("stdio"),
      command: z.string().trim().min(1).max(4096),
      args: z.array(z.string().max(16_384)),
      cwd: z.string().max(4096).nullable().optional(),
      env: z.array(namedTransportValueSchema),
      // Non-secret environment values a stock MCP server needs (`JAVA_HOME`, a
      // tool path, a schema-profile flag). Secrets stay in `env` bindings.
      environment: z.record(z.string().max(128), z.string().max(4096)).optional(),
    })
    .strict(),
]);

export const mcpServerConfigurationSchema = z
  .object({
    plugin: z.object({ manifestPath: z.string(), contentHash: z.string(), version: z.string() }).strict().optional(),
    tools: z.array(mcpToolConfigurationSchema).max(2048).optional(),
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    enabled: z.boolean(),
    autoConnect: z.boolean(),
    transport: connectionConfigurationSchema,
  })
  .strict();

export const externalAgentPermissionModeSchema = z.enum([
  "never",
  "approveForMe",
  "dangerouslyBypassApprovalsAndSandbox",
  "dontAsk",
  "acceptEdits",
  "auto",
  "plan",
  "bypassPermissions",
]);

export type ExternalAgentPermissionMode = z.infer<
  typeof externalAgentPermissionModeSchema
>;

/** Modes each installed adapter can express; mirrors the native validator. */
export const EXTERNAL_AGENT_PERMISSION_MODES: Readonly<
  Record<string, readonly ExternalAgentPermissionMode[]>
> = {
  codex_app_server: [
    "never",
    "approveForMe",
    "dangerouslyBypassApprovalsAndSandbox",
  ],
  claude_code: [
    "dontAsk",
    "acceptEdits",
    "auto",
    "plan",
    "bypassPermissions",
  ],
};

/** Reasoning efforts a target may fix, and the subset the CLI accepts. */
export const EXTERNAL_AGENT_REASONING_EFFORTS = [
  "none",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
] as const;

/** Reasoning efforts the installed Claude Code CLI accepts. */
export const EXTERNAL_AGENT_CLAUDE_REASONING_EFFORTS: readonly string[] = [
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
];

export const externalAgentConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    adapter: stableIdSchema,
    enabled: z.boolean(),
    connection: connectionConfigurationSchema,
    credentialBindings: z.array(credentialBindingSchema),
    mcpServerIds: z.array(stableIdSchema),
    capabilities: z
      .object({
        progress: z.boolean(),
        continuation: z.boolean(),
        cancellation: z.boolean(),
        approvals: z.boolean(),
      })
      .strict(),
    configuration: z.record(z.string(), z.unknown()),
    // Optional so a document saved before these fields existed still decodes.
    permissionMode: externalAgentPermissionModeSchema.optional(),
    model: z.string().trim().min(1).max(256).optional(),
    reasoningEffort: z
      .enum(EXTERNAL_AGENT_REASONING_EFFORTS)
      .optional(),
  })
  .strict();

export const dataConfigurationSchema = z
  .object({
    portableHistoryEnabled: z.boolean(),
    detailedCaptureEnabled: z.boolean(),
    detailedCaptureRetentionDays: z.number().int().positive().nullable().optional(),
    localHistoryRetentionDays: z.number().int().positive().nullable().optional(),
    portableDirectory: z.string().max(4096),
  })
  .strict();

export const projectConfigurationSchema = z
  .object({
    id: stableIdSchema,
    name: z.string().trim().min(1).max(256),
    workspace: z
      .object({
        kind: z.enum([
          "local_directory",
          "git_worktree",
          "container_mount",
          "remote",
        ]),
        location: z.string().trim().min(1).max(4096),
      })
      .strict(),
    defaultWorkflowId: stableIdSchema.nullable().optional(),
    portableHistoryEnabled: z.boolean(),
  })
  .strict();

export const appearanceConfigurationSchema = z
  .object({
    mode: z.enum(["system", "light", "dark"]),
    fontScale: z.number().min(0.75).max(2),
  })
  .strict();

/** Selections a new Chat starts from, written by the host after each turn. */
export const chatDefaultsConfigurationSchema = z
  .object({
    workflowId: stableIdSchema.optional(),
    projectId: stableIdSchema.optional(),
    approvalMode: z
      .enum(["ask_for_approval", "approve_for_me", "full_access"])
      .optional(),
  })
  .strict()
  .default({});

/** Window placement and panel separators, written by the desktop host. */
export const layoutConfigurationSchema = z
  .object({
    x: z.number().int().optional(),
    y: z.number().int().optional(),
    width: z.number().int().positive().optional(),
    height: z.number().int().positive().optional(),
    historyPaneWidth: z.number().int().positive().optional(),
    maximized: z.boolean().optional(),
    inspectorPaneWidth: z.number().int().positive().optional(),
    scaleFactor: z.number().positive().optional(),
  })
  .strict()
  .default({});

/** Delegated-subagent conversation tab presentation, edited in Settings. */
export const subagentViewConfigurationSchema = z
  .object({
    autoOpen: z.boolean().default(true),
    autoClose: z.boolean().default(false),
  })
  .strict();

/** Desktop integration preferences the shell needs when acting on a file. */
export const desktopConfigurationSchema = z
  .object({
    editor: z.string().trim().min(1).max(4_096).optional(),
  })
  .strict()
  .default({});

export const comfyUiParameterKindSchema = z.enum([
  "string",
  "integer",
  "number",
  "boolean",
  "upload_image",
]);

export const comfyUiToolParameterSchema = z
  .object({
    name: z.string().max(64),
    description: z.string().max(2_000),
    valueKind: comfyUiParameterKindSchema,
    required: z.boolean(),
    defaultValue: z.unknown().nullable(),
    nodeId: z.string().max(256),
    inputName: z.string().max(256),
    choices: z.array(z.unknown()).max(512),
  })
  .strict();

export const comfyUiWorkflowToolSchema = z
  .object({
    id: z.string().max(128),
    name: z.string().trim().min(1).max(256),
    description: z.string().max(2_000),
    workflowPath: z.string().trim().min(1).max(4_096),
    enabled: z.boolean(),
    parameters: z.array(comfyUiToolParameterSchema).max(128),
    timeoutSeconds: z.number().int().min(30).max(3_600).optional(),
  })
  .strict();

/**
 * Default ComfyUI section value, matching what the Rust section serializes for
 * a profile that has never configured ComfyUI. Exported so a preview snapshot
 * and a test fixture carry the exact same shape.
 */
export const DEFAULT_COMFYUI_CONFIGURATION = {
  endpoint: "http://127.0.0.1:8188/",
  installPath: null,
  launchArguments: ["main.py", "--listen", "127.0.0.1"],
  autoStart: false,
  workflowFolder: null,
  workflowTools: [],
};

export const comfyUiConfigurationSchema = z
  .object({
    endpoint: z.string().trim().max(4_096),
    installPath: z.string().max(4_096).nullable(),
    launchArguments: z.array(z.string().max(1_024)).max(32),
    autoStart: z.boolean(),
    workflowFolder: z.string().max(4_096).nullable(),
    workflowTools: z.array(comfyUiWorkflowToolSchema).max(256),
  })
  .strict()
  .default(DEFAULT_COMFYUI_CONFIGURATION);

export const telegramConfigurationSchema = z
  .object({
    enabled: z.boolean().default(false),
    credentialRef: stableIdSchema.optional(),
    botUsername: z.string().min(1).max(256).optional(),
    notificationChatId: z.string().min(1).max(256).optional(),
    notificationChatLabel: z.string().min(1).max(256).optional(),
    pairedUserId: z.string().min(1).max(256).optional(),
  })
  .strict()
  .default({ enabled: false });

export const settingsConfigurationV2Schema = z
  .object({
    approvals: z.object({ defaultMode: z.enum(["ask_for_approval", "approve_for_me", "full_access"]).default("ask_for_approval") }).strict().default({ defaultMode: "ask_for_approval" }),
    schemaVersion: z.literal(2),
    providers: z.array(providerConfigurationSchema),
    modelTiers: z.array(modelTierConfigurationSchema),
    credentials: z.array(credentialMetadataConfigurationSchema),
    tools: z.array(builtInToolConfigurationSchema),
    extensions: z.array(extensionConfigurationSchema),
    mcpServers: z.array(mcpServerConfigurationSchema),
    externalAgents: z.array(externalAgentConfigurationSchema),
    data: dataConfigurationSchema,
    projects: z.array(projectConfigurationSchema),
    appearance: appearanceConfigurationSchema,
    chatDefaults: chatDefaultsConfigurationSchema,
    layout: layoutConfigurationSchema,
    subagents: subagentViewConfigurationSchema.optional(),
    desktop: desktopConfigurationSchema,
    comfyui: comfyUiConfigurationSchema,
    telegram: telegramConfigurationSchema,
    /*
     * Marker for the one-time "bundled tools are available by default" step.
     * The core owns it; the editor only round-trips it.
     */
    toolsDefaultedEnabled: z.boolean().optional(),
  })
  .strict();

export const providerHealthSnapshotV2Schema = z
  .object({
    providerId: stableIdSchema,
    state: z.enum([
      "unconfigured",
      "configured",
      "testing",
      "ready",
      "error",
      "disabled",
    ]),
    detail: z.string().nullable(),
  })
  .strict();

export const mcpServerRuntimeStatusSchema = z
  .object({
    serverId: z.string().min(1),
    state: z.enum(["stopped", "starting", "running", "degraded", "failed"]),
    running: z.boolean(),
    detail: z.string().nullable().optional(),
    inFlight: z.number().int().nonnegative(),
    toolCount: z.number().int().nonnegative(),
    protocolVersion: z.string().nullable().optional(),
    startedAtMillis: z.number().int().nonnegative().nullable().optional(),
  })
  .strict();

export const settingsV2SnapshotSchema = z
  .object({
    toolPluginDirectory: z.string().optional(),
    toolPlugins: z.array(z.object({ path: z.string(), server: mcpServerConfigurationSchema.nullable(), error: z.string().nullable() }).strict()).optional(),
    version: z.number().int().positive(),
    schemaVersion: z.literal(2),
    settings: settingsConfigurationV2Schema,
    providerHealth: z.array(providerHealthSnapshotV2Schema),
    mcpRuntime: z.array(mcpServerRuntimeStatusSchema).optional(),
  })
  .strict();

/** One recovered-configuration problem, addressed by JSON path. */
export interface SettingsProblem {
  /** Location in the snapshot document, e.g. `toolPlugins[2].server.transport`. */
  readonly path: string;
  /** The validator's own message, kept verbatim so it can be acted on. */
  readonly message: string;
}

/**
 * A snapshot that always loads, plus whatever the validator had to reject.
 *
 * Settings are a document of many independent entries (providers, MCP servers,
 * plugins, agents, projects…). One malformed entry must not make the whole
 * panel unusable, so entries are validated one at a time: good ones are kept,
 * bad ones are dropped from the editable draft and reported here with their
 * exact path. The caller must treat a non-empty `problems` list as a reason to
 * keep the document read-only, because saving the filtered draft would delete
 * the entries that could not be represented.
 */
export type SettingsV2SnapshotLoad = SettingsV2Snapshot & {
  readonly problems: readonly SettingsProblem[];
};

const SETTINGS_COLLECTIONS = {
  providers: providerConfigurationSchema,
  modelTiers: modelTierConfigurationSchema,
  credentials: credentialMetadataConfigurationSchema,
  tools: builtInToolConfigurationSchema,
  extensions: extensionConfigurationSchema,
  mcpServers: mcpServerConfigurationSchema,
  externalAgents: externalAgentConfigurationSchema,
  projects: projectConfigurationSchema,
} as const;

function describeIssues(issues: readonly { path: readonly PropertyKey[]; message: string }[]): string {
  return issues
    .map((issue) => (issue.path.length > 0 ? `${issue.path.map(String).join(".")}: ${issue.message}` : issue.message))
    .join("; ");
}

/**
 * Validates a settings snapshot without letting one bad entry hide the rest.
 *
 * The envelope itself must be a settings snapshot; inside it, every collection
 * entry is validated independently. A structurally broken document still throws
 * with the offending paths, so the caller can show a specific error instead of a
 * blank panel.
 */
export function parseSettingsV2Snapshot(raw: unknown): SettingsV2SnapshotLoad {
  if (raw === null || typeof raw !== "object") {
    throw new Error("settings snapshot is not an object");
  }
  const envelope = raw as Record<string, unknown>;
  const problems: SettingsProblem[] = [];

  const rawSettings = envelope.settings;
  if (rawSettings === null || typeof rawSettings !== "object") {
    throw new Error("settings snapshot has no settings object");
  }
  const settingsRecord = rawSettings as Record<string, unknown>;

  const recoveredSettings: Record<string, unknown> = { ...settingsRecord };
  for (const [key, itemSchema] of Object.entries(SETTINGS_COLLECTIONS)) {
    const value = settingsRecord[key];
    if (value === undefined) continue;
    if (!Array.isArray(value)) {
      problems.push({ path: `settings.${key}`, message: "must be an array" });
      recoveredSettings[key] = [];
      continue;
    }
    const kept: unknown[] = [];
    value.forEach((item, index) => {
      const parsed = itemSchema.safeParse(item);
      if (parsed.success) {
        kept.push(parsed.data);
      } else {
        problems.push({ path: `settings.${key}[${index}]`, message: describeIssues(parsed.error.issues) });
      }
    });
    recoveredSettings[key] = kept;
  }

  const settings = settingsConfigurationV2Schema.safeParse(recoveredSettings);
  if (!settings.success) {
    const paths = settings.error.issues
      .map((issue) => `settings.${issue.path.map(String).join(".") || "(root)"}: ${issue.message}`)
      .join("; ");
    throw new Error(`settings document is invalid: ${paths}`);
  }

  const recoveredPlugins = (() => {
    const value = envelope.toolPlugins;
    if (value === undefined) return undefined;
    if (!Array.isArray(value)) {
      problems.push({ path: "toolPlugins", message: "must be an array" });
      return [];
    }
    const pluginSchema = z.object({ path: z.string(), server: mcpServerConfigurationSchema.nullable(), error: z.string().nullable() }).strict();
    const kept: unknown[] = [];
    value.forEach((item, index) => {
      const parsed = pluginSchema.safeParse(item);
      if (parsed.success) {
        kept.push(parsed.data);
      } else {
        problems.push({ path: `toolPlugins[${index}]`, message: describeIssues(parsed.error.issues) });
      }
    });
    return kept;
  })();

  const recoveredHealth = (() => {
    const value = envelope.providerHealth;
    if (!Array.isArray(value)) {
      problems.push({ path: "providerHealth", message: "must be an array" });
      return [];
    }
    const kept: unknown[] = [];
    value.forEach((item, index) => {
      const parsed = providerHealthSnapshotV2Schema.safeParse(item);
      if (parsed.success) {
        kept.push(parsed.data);
      } else {
        problems.push({ path: `providerHealth[${index}]`, message: describeIssues(parsed.error.issues) });
      }
    });
    return kept;
  })();

  const version = envelope.version;
  if (typeof version !== "number" || !Number.isInteger(version) || version <= 0) {
    throw new Error("settings snapshot has no valid version");
  }

  const recoveredMcpRuntime = (() => {
    const value = envelope.mcpRuntime;
    if (value === undefined) return undefined;
    if (!Array.isArray(value)) return [];
    return value.flatMap((item) => {
      const parsed = mcpServerRuntimeStatusSchema.safeParse(item);
      return parsed.success ? [parsed.data] : [];
    });
  })();

  const snapshot: SettingsV2SnapshotLoad = {
    version,
    schemaVersion: 2,
    settings: settings.data,
    providerHealth: recoveredHealth as SettingsV2Snapshot["providerHealth"],
    ...(recoveredMcpRuntime === undefined
      ? {}
      : { mcpRuntime: recoveredMcpRuntime as SettingsV2Snapshot["mcpRuntime"] }),
    ...(recoveredPlugins === undefined
      ? {}
      : { toolPlugins: recoveredPlugins as SettingsV2Snapshot["toolPlugins"] }),
    ...(typeof envelope.toolPluginDirectory === "string"
      ? { toolPluginDirectory: envelope.toolPluginDirectory }
      : {}),
    problems,
  };
  return snapshot;
}

export function settingsProblems(snapshot: SettingsV2Snapshot): readonly SettingsProblem[] {
  const problems = (snapshot as { problems?: unknown }).problems;
  return Array.isArray(problems) ? (problems as readonly SettingsProblem[]) : [];
}

/** One-line summary of recovered problems, bounded so a banner stays readable. */
export function describeSettingsProblems(problems: readonly SettingsProblem[], limit = 4): string {
  const shown = problems
    .slice(0, limit)
    .map((problem) => `${problem.path}: ${problem.message}`)
    .join(" | ");
  const more = problems.length > limit ? ` (+${problems.length - limit} more)` : "";
  return `${problems.length} configuration problem${problems.length === 1 ? "" : "s"} found; settings are read-only until they are fixed. ${shown}${more}`;
}

export type ModelTarget = z.infer<typeof modelTargetSchema>;
export type ModelConfiguration = z.infer<typeof modelConfigurationSchema>;
export type ProviderConfiguration = z.infer<typeof providerConfigurationSchema>;
export type ModelTierConfiguration = z.infer<typeof modelTierConfigurationSchema>;
export type CredentialMetadataConfiguration = z.infer<
  typeof credentialMetadataConfigurationSchema
>;
export type BuiltInToolConfiguration = z.infer<
  typeof builtInToolConfigurationSchema
>;
export type ExtensionConfiguration = z.infer<
  typeof extensionConfigurationSchema
>;
export type ConnectionConfiguration = z.infer<
  typeof connectionConfigurationSchema
>;
export type McpServerConfiguration = z.infer<
  typeof mcpServerConfigurationSchema
>;
export type ExternalAgentConfiguration = z.infer<
  typeof externalAgentConfigurationSchema
>;
export type DataConfiguration = z.infer<typeof dataConfigurationSchema>;
export type ProjectConfiguration = z.infer<typeof projectConfigurationSchema>;
export type AppearanceConfiguration = z.infer<
  typeof appearanceConfigurationSchema
>;
export type SettingsConfigurationV2 = z.infer<
  typeof settingsConfigurationV2Schema
>;
export type SubagentViewConfiguration = z.infer<
  typeof subagentViewConfigurationSchema
>;
export type DesktopConfiguration = z.infer<
  typeof desktopConfigurationSchema
>;
export type ComfyUiParameterKind = z.infer<
  typeof comfyUiParameterKindSchema
>;
export type ComfyUiToolParameter = z.infer<
  typeof comfyUiToolParameterSchema
>;
export type ComfyUiWorkflowTool = z.infer<
  typeof comfyUiWorkflowToolSchema
>;
export type ComfyUiConfiguration = z.infer<
  typeof comfyUiConfigurationSchema
>;
export type TelegramConfiguration = z.infer<
  typeof telegramConfigurationSchema
>;
export type ProviderHealthSnapshotV2 = z.infer<
  typeof providerHealthSnapshotV2Schema
>;
export type McpServerRuntimeStatus = z.infer<
  typeof mcpServerRuntimeStatusSchema
>;
export type SettingsV2Snapshot = z.infer<typeof settingsV2SnapshotSchema>;

export const STANDARD_TIER_IDS = [
  "tier:fast",
  "tier:simple",
  "tier:balanced",
  "tier:quality",
] as const;

export type SettingsValidationIssue = {
  readonly section:
    | "approvals"
    | "providers"
    | "model_tiers"
    | "credentials"
    | "tools"
    | "tool_plugins"
    | "extensions"
    | "mcp"
    | "external_agents"
    | "data"
    | "projects"
    | "appearance"
    | "desktop"
    | "comfyui"
    | "telegram";
  readonly path: string;
  readonly message: string;
};

/** Validates cross-record references that individual JSON schemas cannot prove. */
export function validateSettingsConfiguration(
  settings: SettingsConfigurationV2,
): readonly SettingsValidationIssue[] {
  const issues: SettingsValidationIssue[] = [];
  const providerIds = uniqueIds(
    settings.providers.map(({ id }) => id),
    "providers",
    "providers",
    issues,
  );
  const modelKeys = new Set<string>();
  for (const provider of settings.providers) {
    const urlIssue = secretFreeHttpUrlIssue(provider.baseUrl);
    if (urlIssue !== null) {
      issues.push({
        section: "providers",
        path: `providers.${provider.id}.baseUrl`,
        message: `Provider base URL ${urlIssue}`,
      });
    }
    const modelIds = new Set<string>();
    for (const model of provider.models) {
      if (modelIds.has(model.id)) {
        issues.push({
          section: "providers",
          path: `providers.${provider.id}.models.${model.id}`,
          message: "Model IDs must be unique within a provider.",
        });
      }
      modelIds.add(model.id);
      modelKeys.add(targetKey({ providerId: provider.id, modelId: model.id }));
    }
    // A provider that defines no models yet is inert, so it may be enabled
    // while it is still being set up; the requirement applies once it actually
    // defines models, where an all-disabled set makes the enabled flag a lie.
    if (
      provider.enabled &&
      provider.models.length > 0 &&
      !provider.models.some(({ enabled }) => enabled)
    ) {
      issues.push({
        section: "providers",
        path: `providers.${provider.id}.enabled`,
        message: "An enabled provider must contain at least one enabled model.",
      });
    }
  }
  const comfyUiEndpointIssue = secretFreeHttpUrlIssue(settings.comfyui.endpoint);
  if (comfyUiEndpointIssue !== null) {
    issues.push({
      section: "comfyui",
      path: "comfyui.endpoint",
      message: `ComfyUI endpoint ${comfyUiEndpointIssue}`,
    });
  }
  const comfyUiToolIds = new Set<string>();
  for (const tool of settings.comfyui.workflowTools) {
    const toolPath = `comfyui.workflowTools.${tool.id}`;
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/u.test(tool.id)) {
      issues.push({
        section: "comfyui",
        path: toolPath,
        message:
          "Workflow tool ID must start with an alphanumeric character and contain only letters, numbers, '-', '_' or '.'.",
      });
    }
    if (comfyUiToolIds.has(tool.id)) {
      issues.push({
        section: "comfyui",
        path: toolPath,
        message: "Workflow tool IDs must be unique.",
      });
    }
    comfyUiToolIds.add(tool.id);
    if (
      tool.timeoutSeconds !== undefined &&
      (!Number.isInteger(tool.timeoutSeconds) ||
        tool.timeoutSeconds < 30 ||
        tool.timeoutSeconds > 3_600)
    ) {
      issues.push({
        section: "comfyui",
        path: `${toolPath}.timeoutSeconds`,
        message:
          "Workflow tool timeoutSeconds must be an integer from 30 through 3600.",
      });
    }
    const parameterNames = new Set<string>();
    for (const parameter of tool.parameters) {
      const parameterPath = `${toolPath}.parameters.${parameter.name}`;
      if (!/^[A-Za-z_][A-Za-z0-9_]{0,63}$/u.test(parameter.name)) {
        issues.push({
          section: "comfyui",
          path: parameterPath,
          message:
            "Parameter name must start with a letter or underscore and contain only letters, numbers or underscores.",
        });
      }
      if (parameterNames.has(parameter.name)) {
        issues.push({
          section: "comfyui",
          path: parameterPath,
          message: "Parameter names must be unique within a workflow tool.",
        });
      }
      parameterNames.add(parameter.name);
      if (parameter.nodeId.trim() === "") {
        issues.push({
          section: "comfyui",
          path: parameterPath,
          message: "Parameter node ID must not be empty.",
        });
      }
      if (parameter.inputName.trim() === "") {
        issues.push({
          section: "comfyui",
          path: parameterPath,
          message: "Parameter input name must not be empty.",
        });
      }
    }
  }
  const credentialRefs = uniqueIds(
    settings.credentials.map(({ credentialRef }) => credentialRef),
    "credentials",
    "credentials",
    issues,
  );
  const credentialFields = new Map(
    settings.credentials.map((credential) => [
      credential.credentialRef,
      new Set(credential.fieldNames),
    ]),
  );
  for (const credential of settings.credentials) {
    if (credential.boundEndpoint == null) continue;
    const endpointIssue = secretFreeHttpUrlIssue(credential.boundEndpoint);
    if (endpointIssue !== null) {
      issues.push({
        section: "credentials",
        path: `credentials.${credential.credentialRef}.boundEndpoint`,
        message: `Credential-bound endpoint ${endpointIssue}`,
      });
    }
  }
  for (const provider of settings.providers) {
    if (
      provider.credentialRef !== null &&
      provider.credentialRef !== undefined &&
      !credentialRefs.has(provider.credentialRef)
    ) {
      issues.push({
        section: "providers",
        path: `providers.${provider.id}.credentialRef`,
        message: "Provider references an unknown credential.",
      });
    }
    const credential = settings.credentials.find(
      ({ credentialRef }) => credentialRef === provider.credentialRef,
    );
    if (
      credential?.boundProviderId != null &&
      (credential.boundProviderId !== provider.id ||
        credential.boundEndpoint !== provider.baseUrl)
    ) {
      issues.push({
        section: "providers",
        path: `providers.${provider.id}.credentialRef`,
        message:
          "Provider cannot use a credential bound to another provider or endpoint.",
      });
    }
    if (
      credential !== undefined &&
      !credential.fieldNames.includes("api_key")
    ) {
      issues.push({
        section: "providers",
        path: `providers.${provider.id}.credentialRef`,
        message:
          "Installed provider adapters require a credential with an api_key field.",
      });
    }
  }
  const tierIds = uniqueIds(
    settings.modelTiers.map(({ id }) => id),
    "model_tiers",
    "model tiers",
    issues,
  );
  for (const standardId of STANDARD_TIER_IDS) {
    const tier = settings.modelTiers.find(({ id }) => id === standardId);
    if (tier === undefined || tier.kind !== "standard") {
      issues.push({
        section: "model_tiers",
        path: `modelTiers.${standardId}`,
        message: `${standardId} must always exist as a standard tier.`,
      });
    }
  }
  for (const tier of settings.modelTiers) {
    const targets = resolutionTargets(tier.resolution);
    if (tier.resolution.strategy === "fallback" && targets.length < 2) {
      issues.push({
        section: "model_tiers",
        path: `modelTiers.${tier.id}.resolution`,
        message: "Ordered fallback requires at least two model targets.",
      });
    }
    const targetKeys = targets.map(targetKey);
    if (new Set(targetKeys).size !== targetKeys.length) {
      issues.push({
        section: "model_tiers",
        path: `modelTiers.${tier.id}.resolution`,
        message: "Tier candidates must not contain duplicate model targets.",
      });
    }
    for (const target of targets) {
      if (!providerIds.has(target.providerId) || !modelKeys.has(targetKey(target))) {
        issues.push({
          section: "model_tiers",
          path: `modelTiers.${tier.id}.resolution`,
          message: `Tier target ${target.providerId}/${target.modelId} is unresolved.`,
        });
      }
    }
  }
  void tierIds;
  const mcpIds = uniqueIds(
    settings.mcpServers.map(({ id }) => id),
    "mcp",
    "MCP servers",
    issues,
  );
  for (const server of settings.mcpServers) {
    // A plugin-backed connection is configured in the Tool Plugins section, so
    // a problem with it is reported there rather than on the general MCP tab.
    const section = server.plugin ? "tool_plugins" : "mcp";
    if (server.autoConnect) {
      issues.push({
        section,
        path: `mcpServers.${server.id}.autoConnect`,
        message:
          "Connect at launch is unavailable; this build supports only explicit one-shot Discover and Test sessions.",
      });
    }
    for (const binding of connectionBindings(server.transport)) {
      const credential = settings.credentials.find(
        ({ credentialRef }) => credentialRef === binding.credentialRef,
      );
      if (credential?.boundProviderId != null) {
        issues.push({
          section,
          path: `mcpServers.${server.id}.transport`,
          message:
            "Provider-scoped credentials cannot be injected into an MCP server.",
        });
      }
    }
  }
  const editor = settings.desktop?.editor;
  if (editor !== undefined) {
    const trimmed = editor.trim();
    const bareCommand = !/[/\\]/.test(trimmed);
    if (
      trimmed.length === 0 ||
      trimmed.length > 4_096 ||
      /[\u0000-\u001f\u007f]/.test(trimmed) ||
      (!bareCommand && !trimmed.startsWith("/") && !/^[A-Za-z]:[/\\]/.test(trimmed))
    )
      issues.push({
        section: "desktop",
        path: "desktop.editor",
        message:
          "The editor command must be an absolute path or one bare command name from PATH.",
      });
  }
  validateConnectionCredentials(settings.mcpServers, credentialFields, issues);
  for (const agent of settings.externalAgents) {
    validateConnection(
      agent.connection,
      "external_agents",
      `externalAgents.${agent.id}.connection`,
      credentialFields,
      issues,
      {
        adapterEnvironmentBindings: agent.credentialBindings,
        adapterEnvironmentPath: `externalAgents.${agent.id}.credentialBindings`,
        codexAppServer: agent.adapter === "codex_app_server",
      },
    );
    validateBindings(
      agent.credentialBindings,
      credentialFields,
      "external_agents",
      `externalAgents.${agent.id}`,
      issues,
    );
    for (const binding of [
      ...connectionBindings(agent.connection),
      ...agent.credentialBindings,
    ]) {
      const credential = settings.credentials.find(
        ({ credentialRef }) => credentialRef === binding.credentialRef,
      );
      if (credential?.boundProviderId != null) {
        issues.push({
          section: "external_agents",
          path: `externalAgents.${agent.id}.credentialBindings`,
          message:
            "Provider-scoped credentials cannot be injected into an external agent.",
        });
      }
    }
    if (
      agent.capabilities.progress ||
      agent.capabilities.continuation ||
      agent.capabilities.cancellation ||
      agent.capabilities.approvals
    ) {
      issues.push({
        section: "external_agents",
        path: `externalAgents.${agent.id}.capabilities`,
        message:
          "Negotiated capabilities are ephemeral probe output and cannot be persisted by generic or dedicated Settings commands.",
      });
    }
    if (agent.adapter === "codex_app_server") {
      if (agent.connection.transport !== "stdio") {
        issues.push({
          section: "external_agents",
          path: `externalAgents.${agent.id}.connection.transport`,
          message: "Codex App Server supports only its local STDIO transport.",
        });
      }
      if (agent.mcpServerIds.length > 0) {
        issues.push({
          section: "external_agents",
          path: `externalAgents.${agent.id}.mcpServerIds`,
          message:
            "The installed Codex handshake does not consume MCP forwarding metadata.",
        });
      }
      if (Object.keys(agent.configuration).length > 0) {
        issues.push({
          section: "external_agents",
          path: `externalAgents.${agent.id}.configuration`,
          message:
            "The installed Codex handshake does not consume adapter configuration fields.",
        });
      }
    }
    for (const serverId of agent.mcpServerIds) {
      if (!mcpIds.has(serverId)) {
        issues.push({
          section: "external_agents",
          path: `externalAgents.${agent.id}.mcpServerIds`,
          message: `External agent references unknown MCP server ${serverId}.`,
        });
      }
    }
    // A delegation target may only fix a policy its own adapter can express.
    const modes = EXTERNAL_AGENT_PERMISSION_MODES[agent.adapter] ?? [];
    if (agent.permissionMode !== undefined && !modes.includes(agent.permissionMode)) {
      issues.push({
        section: "external_agents",
        path: `externalAgents.${agent.id}.permissionMode`,
        message: `Adapter ${agent.adapter} cannot express permission mode ${agent.permissionMode}.`,
      });
    }
    if (
      agent.reasoningEffort !== undefined &&
      agent.adapter === "claude_code" &&
      !EXTERNAL_AGENT_CLAUDE_REASONING_EFFORTS.includes(agent.reasoningEffort)
    ) {
      issues.push({
        section: "external_agents",
        path: `externalAgents.${agent.id}.reasoningEffort`,
        message: `The installed Claude Code adapter does not accept reasoning effort ${agent.reasoningEffort}.`,
      });
    }
  }
  for (const tool of settings.tools) {
    validateBindings(
      tool.credentialBindings,
      credentialFields,
      "tools",
      `tools.${tool.id}`,
      issues,
    );
    if (tool.credentialBindings.length > 0 && tool.id !== "tool.web_search") {
      issues.push({
        section: "tools",
        path: `tools.${tool.id}.credentialBindings`,
        message:
          "Installed built-in adapters do not consume credential bindings.",
      });
    }
    if (tool.id === "tool.web_search") {
      if (!webSearchConfigurationIsValid(tool)) {
        issues.push({
          section: "tools",
          path: `tools.${tool.id}.credentialBindings`,
          message:
            "The selected web-search provider tier and api_key binding do not satisfy the installed adapter contract.",
        });
      }
      for (const binding of tool.credentialBindings) {
        const credential = settings.credentials.find(
          ({ credentialRef }) => credentialRef === binding.credentialRef,
        );
        if (credential?.boundProviderId != null) {
          issues.push({
            section: "tools",
            path: `tools.${tool.id}.credentialBindings`,
            message:
              "Web search requires an unbound integration credential so it cannot cross a model-provider endpoint binding.",
          });
        }
      }
    }
  }
  uniqueIds(
    settings.extensions.map(({ id }) => id),
    "extensions",
    "extensions",
    issues,
  );
  for (const extension of settings.extensions) {
    if (extension.trustAccepted && extension.status !== "installed") {
      issues.push({
        section: "extensions",
        path: `extensions.${extension.id}.trustAccepted`,
        message:
          "Trust can be accepted only after native installation verification.",
      });
    }
    if (
      extension.enabled &&
      (extension.status !== "installed" || !extension.trustAccepted)
    ) {
      issues.push({
        section: "extensions",
        path: `extensions.${extension.id}.enabled`,
        message:
          "Enabled legacy extension metadata requires verified installation and explicit trust metadata; this build does not provide extension enablement or execution.",
      });
    }
  }
  uniqueIds(
    settings.externalAgents.map(({ id }) => id),
    "external_agents",
    "external agents",
    issues,
  );
  uniqueIds(
    settings.projects.map(({ id }) => id),
    "projects",
    "projects",
    issues,
  );
  for (const project of settings.projects) {
    if (project.portableHistoryEnabled) {
      issues.push({
        section: "projects",
        path: `projects.${project.id}.portableHistoryEnabled`,
        message:
          "Portable project history is unavailable; current Chats use local SQLite history.",
      });
    }
  }
  if (
    settings.data.portableHistoryEnabled ||
    settings.data.detailedCaptureEnabled ||
    settings.data.detailedCaptureRetentionDays != null ||
    settings.data.localHistoryRetentionDays != null
  ) {
    issues.push({
      section: "data",
      path: "data",
      message:
        "Portable history, detailed capture, and retention policies are not active in this build and must remain disabled.",
    });
  }
  if (
    settings.data.portableDirectory.trim() === "" ||
    settings.data.portableDirectory.startsWith("/") ||
    settings.data.portableDirectory.startsWith("\\") ||
    settings.data.portableDirectory.split(/[\\/]/u).includes("..")
  ) {
    issues.push({
      section: "data",
      path: "data.portableDirectory",
      message: "Portable directory must be a non-empty project-relative path.",
    });
  }
  return issues;
}

function connectionBindings(
  connection: ConnectionConfiguration,
): readonly CredentialBindingConfiguration[] {
  return connection.transport === "http"
    ? connection.headers
    : connection.env;
}

function uniqueIds(
  values: readonly string[],
  section: SettingsValidationIssue["section"],
  label: string,
  issues: SettingsValidationIssue[],
): ReadonlySet<string> {
  const result = new Set<string>();
  for (const value of values) {
    if (result.has(value)) {
      issues.push({
        section,
        path: label,
        message: `Duplicate ${label} identifier ${value}.`,
      });
    }
    result.add(value);
  }
  return result;
}

function resolutionTargets(
  resolution: ModelTierConfiguration["resolution"],
): readonly ModelTarget[] {
  switch (resolution.strategy) {
    case "unconfigured":
      return [];
    case "exact":
      return [resolution.target];
    case "fallback":
      return resolution.targets;
    case "policy":
      return resolution.candidates;
  }
}

function targetKey(target: ModelTarget): string {
  return `${target.providerId}\u0000${target.modelId}`;
}

function validateConnectionCredentials(
  servers: readonly McpServerConfiguration[],
  credentialFields: ReadonlyMap<string, ReadonlySet<string>>,
  issues: SettingsValidationIssue[],
): void {
  for (const server of servers) {
    validateConnection(
      server.transport,
      server.plugin ? "tool_plugins" : "mcp",
      `mcpServers.${server.id}`,
      credentialFields,
      issues,
      { mcp: true },
    );
  }
}

type ConnectionValidationOptions = {
  readonly mcp?: boolean;
  readonly adapterEnvironmentBindings?: readonly CredentialBindingConfiguration[];
  readonly adapterEnvironmentPath?: string;
  readonly codexAppServer?: boolean;
};

function validateConnection(
  connection: ConnectionConfiguration,
  section: SettingsValidationIssue["section"],
  path: string,
  credentialFields: ReadonlyMap<string, ReadonlySet<string>>,
  issues: SettingsValidationIssue[],
  options: ConnectionValidationOptions = {},
): void {
  if (connection.transport === "http") {
    const urlIssue = secretFreeHttpUrlIssue(connection.url);
    if (urlIssue !== null) {
      issues.push({
        section,
        path: `${path}.url`,
        message: `Integration URL ${urlIssue}`,
      });
    }
    validateHttpCredentialTargets(
      connection.headers,
      section,
      `${path}.headers`,
      issues,
      options.mcp === true,
    );
    validateEnvironmentCredentialTargets(
      options.adapterEnvironmentBindings ?? [],
      section,
      options.adapterEnvironmentPath ?? `${path}.credentialBindings`,
      issues,
    );
    validateBindings(connection.headers, credentialFields, section, path, issues);
    return;
  }
  if (options.mcp === true) {
    if (connection.cwd != null && !runtimePathIsAbsolute(connection.cwd))
      issues.push({ section, path: path + ".cwd", message: "MCP working directory must be absolute when configured." });
    if (!runtimePathIsAbsolute(unquoteRuntimePath(connection.command)) && !runtimePathIsBareCommand(unquoteRuntimePath(connection.command))) {
      issues.push({
        section,
        path: `${path}.command`,
        message:
          "MCP STDIO executable must be absolute or one bare command name from PATH for the installed native adapter.",
      });
    }
  }
  const environmentBindings = [
    ...connection.env.map((binding, index) => ({
      binding,
      path: `${path}.env.${index}.name`,
    })),
    ...(options.adapterEnvironmentBindings ?? []).map((binding, index) => ({
      binding,
      path: `${options.adapterEnvironmentPath ?? `${path}.credentialBindings`}.${index}.name`,
    })),
  ];
  if (
    options.adapterEnvironmentBindings !== undefined &&
    environmentBindings.length > 256
  ) {
    issues.push({
      section,
      path: options.adapterEnvironmentPath ?? path,
      message:
        "External-agent environment exceeds the 256-binding limit across connection.env and credentialBindings.",
    });
  }
  validateEnvironmentCredentialTargetEntries(
    environmentBindings,
    section,
    issues,
  );
  if (options.codexAppServer === true) {
    if (connection.args[0] !== "app-server") {
      issues.push({
        section,
        path: `${path}.args.0`,
        message:
          "Codex App Server arguments must begin with the explicit app-server subcommand.",
      });
    }
    if (usesNonStdioListener(connection.args)) {
      issues.push({
        section,
        path: `${path}.args`,
        message:
          "Codex App Server supports only --listen stdio or --listen stdio://.",
      });
    }
    if (
      !runtimePathIsAbsolute(connection.command) &&
      !runtimePathIsBareCommand(connection.command)
    ) {
      issues.push({
        section,
        path: `${path}.command`,
        message:
          "Codex App Server executable must be absolute or one bare command name from PATH.",
      });
    }
    if (connection.cwd != null && !runtimePathIsAbsolute(connection.cwd)) {
      issues.push({
        section,
        path: `${path}.cwd`,
        message:
          "Codex App Server working directory must be absolute when configured.",
      });
    }
  }
  validateBindings(connection.env, credentialFields, section, path, issues);
}

function validateHttpCredentialTargets(
  bindings: readonly CredentialBindingConfiguration[],
  section: SettingsValidationIssue["section"],
  path: string,
  issues: SettingsValidationIssue[],
  rejectMcpReservedHeaders: boolean,
): void {
  const names = new Set<string>();
  for (const [index, binding] of bindings.entries()) {
    const targetPath = `${path}.${index}.name`;
    if (!/^[A-Za-z0-9_-]{1,128}$/u.test(binding.name)) {
      issues.push({
        section,
        path: targetPath,
        message:
          "HTTP credential target must be at most 128 ASCII letters, digits, hyphens, or underscores.",
      });
    } else if (
      rejectMcpReservedHeaders &&
      reservedMcpHeaderName(binding.name)
    ) {
      issues.push({
        section,
        path: targetPath,
        message: `HTTP credential target ${binding.name} is reserved by the native MCP transport.`,
      });
    }
    const folded = binding.name.toLowerCase();
    if (names.has(folded)) {
      issues.push({
        section,
        path: targetPath,
        message: `HTTP credential target ${binding.name} is configured more than once; header names are case-insensitive.`,
      });
    }
    names.add(folded);
  }
}

function validateEnvironmentCredentialTargets(
  bindings: readonly CredentialBindingConfiguration[],
  section: SettingsValidationIssue["section"],
  path: string,
  issues: SettingsValidationIssue[],
): void {
  validateEnvironmentCredentialTargetEntries(
    bindings.map((binding, index) => ({
      binding,
      path: `${path}.${index}.name`,
    })),
    section,
    issues,
  );
}

function validateEnvironmentCredentialTargetEntries(
  entries: readonly {
    readonly binding: CredentialBindingConfiguration;
    readonly path: string;
  }[],
  section: SettingsValidationIssue["section"],
  issues: SettingsValidationIssue[],
): void {
  const names = new Set<string>();
  for (const { binding, path } of entries) {
    if (!/^[A-Za-z0-9_]{1,128}$/u.test(binding.name)) {
      issues.push({
        section,
        path,
        message:
          "Environment credential target must be at most 128 ASCII letters, digits, or underscores.",
      });
    }
    const folded = binding.name.toLowerCase();
    if (names.has(folded)) {
      issues.push({
        section,
        path,
        message: `Environment credential target ${binding.name} is configured more than once; names are compared case-insensitively for cross-platform portability.`,
      });
    }
    names.add(folded);
  }
}

function reservedMcpHeaderName(value: string): boolean {
  const name = value.toLowerCase();
  return (
    [
      "accept",
      "connection",
      "content-length",
      "content-type",
      "expect",
      "host",
      "proxy-authorization",
      "transfer-encoding",
      "upgrade",
      "mcp-session-id",
      "mcp-protocol-version",
      "last-event-id",
      "mcp-method",
      "mcp-name",
    ].includes(name) || name.startsWith("mcp-param-")
  );
}

/** Absolute in any supported configuration: a POSIX root, a drive root or a
 * Windows rooted/UNC (including `\\?\extended`) form. A configuration may
 * have been authored on another platform, so both styles validate on every
 * platform; the host resolves what it understands at launch. */
function runtimePathIsAbsolute(value: string): boolean {
  return (
    value.startsWith("/") ||
    value.startsWith("\\") ||
    /^[A-Za-z]:[\\/]/u.test(value)
  );
}

/** Windows users commonly paste a quoted executable path from a shell. */
function unquoteRuntimePath(value: string): string {
  const trimmed = value.trim();
  if (trimmed.length >= 2) {
    const quote = trimmed[0];
    if ((quote === '"' || quote === "'") && trimmed.at(-1) === quote)
      return trimmed.slice(1, -1);
  }
  return trimmed;
}

function runtimePathIsBareCommand(value: string): boolean {
  if (value === "" || value === "." || value === "..") return false;
  return !/[\\/:]/u.test(value);
}

function usesNonStdioListener(arguments_: readonly string[]): boolean {
  return (
    arguments_.some(
      (argument, index) =>
        argument === "--listen" &&
        index + 1 < arguments_.length &&
        arguments_[index + 1] !== "stdio" &&
        arguments_[index + 1] !== "stdio://",
    ) ||
    arguments_.some((argument) => {
      const transport = argument.startsWith("--listen=")
        ? argument.slice("--listen=".length)
        : null;
      return transport !== null && transport !== "stdio" && transport !== "stdio://";
    })
  );
}

function secretFreeHttpUrlIssue(value: string): string | null {
  try {
    const url = new URL(value);
    if (
      (url.protocol !== "http:" && url.protocol !== "https:") ||
      url.hostname === "" ||
      url.username !== "" ||
      url.password !== "" ||
      value.includes("?") ||
      value.includes("#")
    )
      throw new Error();
    return null;
  } catch {
    return "must be an absolute HTTP(S) URL without credentials, query, or fragment.";
  }
}

function validateBindings(
  bindings: readonly {
    readonly credentialRef: string;
    readonly field?: string;
  }[],
  credentialFields: ReadonlyMap<string, ReadonlySet<string>>,
  section: SettingsValidationIssue["section"],
  path: string,
  issues: SettingsValidationIssue[],
): void {
  for (const binding of bindings) {
    const fields = credentialFields.get(binding.credentialRef);
    if (fields === undefined) {
      issues.push({
        section,
        path,
        message: `Unknown credential reference ${binding.credentialRef}.`,
      });
    } else if (binding.field !== undefined && !fields.has(binding.field)) {
      issues.push({
        section,
        path,
        message: `Credential ${binding.credentialRef} has no field named ${binding.field}.`,
      });
    }
  }
}
