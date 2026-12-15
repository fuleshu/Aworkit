import { describe, expect, it } from "vitest";
import {
  builtInToolConfigurationSchema,
  settingsConfigurationV2Schema,
  settingsV2SnapshotSchema,
  validateSettingsConfiguration,
  type SettingsConfigurationV2,
  type SettingsV2Snapshot,
} from "./configuration";
import { settingsDraftIssues } from "./settings-v2/settingsDraft";
import { nativeToolDefaults } from "./toolRegistry";

function configuration(): SettingsConfigurationV2 {
  return {
    schemaVersion: 2,
    approvals: { defaultMode: "ask_for_approval" },
    providers: [
      {
        id: "provider.local",
        name: "Local provider",
        kind: "openai_compatible",
        baseUrl: "http://127.0.0.1:11434/v1",
        enabled: true,
        credentialRef: null,
        configuration: {
          requestTimeoutSeconds: 300,
          maximumToolOutputBytes: 65_536,
        },
        models: [
          {
            id: "model.chat",
            name: "Chat model",
            remoteId: "chat-model",
            enabled: true,
            capabilities: ["text", "tools"],
            parameters: {},
          },
        ],
      },
    ],
    modelTiers: ["fast", "simple", "balanced", "quality"].map(
      (name) => ({
        id: `tier:${name}`,
        name,
        kind: "standard" as const,
        resolution: {
          strategy: "exact" as const,
          target: { providerId: "provider.local", modelId: "model.chat" },
        },
      }),
    ),
    credentials: [],
    tools: [
      {
        id: "tool.project_files",
        name: "Project Files",
        enabled: true,
        requiresProject: true,
        credentialBindings: [],
        configuration: { mode: "read_write" },
      },
    ],
    extensions: [],
    mcpServers: [],
    externalAgents: [],
    data: {
      portableHistoryEnabled: false,
      detailedCaptureEnabled: false,
      portableDirectory: ".aworkit/sessions",
    },
    projects: [],
    appearance: { mode: "system", fontScale: 1 },
    chatDefaults: {},
    layout: {},
    desktop: {},
    comfyui: {
      endpoint: "http://127.0.0.1:8188/",
      installPath: null,
      launchArguments: ["main.py", "--listen", "127.0.0.1"],
      autoStart: false,
      workflowFolder: null,
      workflowTools: [],
    },
    telegram: { enabled: false },
  };
}

describe("Settings configuration v2", () => {
  it("keeps model prices optional and rejects a price that could never be charged", () => {
    const unpriced = configuration();
    expect(settingsConfigurationV2Schema.safeParse(unpriced).success).toBe(true);
    const model = unpriced.providers[0]!.models[0]!;
    const serialized = JSON.stringify(model);
    expect(serialized).not.toContain("inputUsdPerMillion");
    expect(serialized).not.toContain("outputUsdPerMillion");

    const priced = configuration();
    priced.providers[0]!.models[0]!.inputUsdPerMillion = 3;
    priced.providers[0]!.models[0]!.outputUsdPerMillion = 15;
    const parsed = settingsConfigurationV2Schema.parse(priced);
    expect(parsed.providers[0]!.models[0]!.inputUsdPerMillion).toBe(3);
    expect(parsed.providers[0]!.models[0]!.outputUsdPerMillion).toBe(15);

    // Only a complete, real, non-negative pair is a price.
    for (const price of [-0.5, Number.POSITIVE_INFINITY, Number.NaN]) {
      const invalid = configuration();
      invalid.providers[0]!.models[0]!.inputUsdPerMillion = price;
      expect(settingsConfigurationV2Schema.safeParse(invalid).success).toBe(false);
    }
    const cleared = configuration();
    cleared.providers[0]!.models[0]!.inputUsdPerMillion = null;
    cleared.providers[0]!.models[0]!.outputUsdPerMillion = null;
    expect(settingsConfigurationV2Schema.safeParse(cleared).success).toBe(true);
  });

  it("accepts the native file catalog and rejects stale project-only read/search scope", () => {
    const tools = nativeToolDefaults();
    const value = { ...configuration(), tools };
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);
    for (const id of ["tool.files.read", "tool.files.search"]) {
      const tool = tools.find(tool => tool.id === id)!;
      expect(tool.requiresProject).toBe(false);
      expect(builtInToolConfigurationSchema.safeParse({ ...tool, requiresProject: true }).success).toBe(false);
    }
  });

  it("reads the exact snapshot projection of a pre-upgrade subagent contract", () => {
    const settings = { ...configuration(), tools: nativeToolDefaults() };
    const subagent = settings.tools.find((tool) => tool.id === "tool.subagent")!;
    const snapshot = (): SettingsV2Snapshot => ({
      toolPluginDirectory: "C:/profile/tool-plugins",
      toolPlugins: [],
      version: 7,
      schemaVersion: 2,
      settings,
      providerHealth: [],
    });

    // A profile whose stored subagent contract predates the inherited-tool
    // field must stay readable: the trusted core accepts both shapes and only
    // newly frozen Runs acquire the new contract.
    delete subagent.configuration.inheritParentTools;
    expect(settingsV2SnapshotSchema.safeParse(snapshot()).success).toBe(true);

    subagent.configuration.inheritParentTools = true;
    expect(settingsV2SnapshotSchema.safeParse(snapshot()).success).toBe(true);

    // The installed adapter never persists an explicit false or a stray field.
    subagent.configuration.inheritParentTools = false;
    expect(settingsV2SnapshotSchema.safeParse(snapshot()).success).toBe(false);

    delete subagent.configuration.inheritParentTools;
    subagent.configuration.maximumTurns = 4;
    expect(settingsV2SnapshotSchema.safeParse(snapshot()).success).toBe(false);
  });
  it("validates bounded provider runtime controls", () => {
    const value = configuration();
    value.providers[0]!.configuration = {
      requestTimeoutSeconds: 300,
      maximumToolOutputBytes: 65_536,
    };
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);

    value.providers[0]!.configuration = { requestTimeoutSeconds: 3_601 };
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(false);

    value.providers[0]!.configuration = { apiStyle: "responses" };
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);
  });

  it("rejects unknown built-in adapter configuration fields before save", () => {
    const parsed = builtInToolConfigurationSchema.safeParse({
      id: "tool.files.read",
      name: "Project file read",
      enabled: true,
      requiresProject: false,
      credentialBindings: [],
      configuration: {
        authorityMode: "project_files",
        effect: "read",
        maximumBytes: 65_536,
        ignoredByRuntime: true,
      },
    });
    expect(parsed.success).toBe(false);
  });

  it("parses a complete secret-free configuration and resolves its references", () => {
    const parsed = settingsConfigurationV2Schema.parse(configuration());
    expect(validateSettingsConfiguration(parsed)).toEqual([]);
    expect(JSON.stringify(parsed)).not.toMatch(/api.?key|password|secret/i);
  });

  it("keeps every standard tier present even when it is unconfigured", () => {
    const value = configuration();
    value.modelTiers = value.modelTiers.slice(0, 3);
    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        section: "model_tiers",
        path: "modelTiers.tier:quality",
      }),
    );
  });

  it("validates the desktop editor as one launchable command", () => {
    const value = configuration();
    // An absent editor means the operating system's own default application,
    // and no configured editor leaves the command unconstrained.
    expect(validateSettingsConfiguration(value)).toEqual([]);
    expect(validateSettingsConfiguration({ ...value, desktop: {} })).toEqual([]);
    for (const editor of ["code", "/usr/bin/code", "C:\\Tools\\code.exe"])
      expect(
        validateSettingsConfiguration({ ...value, desktop: { editor } }),
      ).toEqual([]);
    // A relative location is refused; the host would resolve it against
    // whatever directory the desktop process happens to have.
    for (const editor of ["./scripts/open.sh", "scripts/open.sh", "   "])
      expect(
        validateSettingsConfiguration({ ...value, desktop: { editor } }),
      ).toContainEqual(
        expect.objectContaining({ section: "desktop", path: "desktop.editor" }),
      );
  });

  it("focuses an invalid desktop editor in its own Settings section", () => {
    const value = { ...configuration(), desktop: { editor: "../code" } };
    expect(settingsDraftIssues(value, {})).toContainEqual(
      expect.objectContaining({
        section: "desktop",
        path: "desktop.editor",
        focusId: "desktop-editor",
      }),
    );
  });

  it("reports unresolved tier and credential references without substituting them", () => {
    const value = configuration();
    value.modelTiers[0] = {
      ...value.modelTiers[0],
      resolution: {
        strategy: "exact",
        target: { providerId: "provider.missing", modelId: "model.missing" },
      },
    };
    value.providers[0] = {
      ...value.providers[0],
      credentialRef: "credential.missing",
    };
    const issues = validateSettingsConfiguration(value);
    expect(issues.map(({ section }) => section)).toEqual(
      expect.arrayContaining(["providers", "model_tiers"]),
    );
    expect(value.modelTiers[0].resolution).toEqual({
      strategy: "exact",
      target: { providerId: "provider.missing", modelId: "model.missing" },
    });
  });

  it("lets an enabled provider exist before it has models, and requires one enabled model once it has any", () => {
    // A freshly added provider is enabled immediately and starts without
    // models; only an all-disabled model set makes the enabled flag a lie.
    const withoutModels = configuration();
    withoutModels.providers[0] = { ...withoutModels.providers[0]!, models: [] };
    expect(
      validateSettingsConfiguration(withoutModels).filter(
        ({ section }) => section === "providers",
      ),
    ).toEqual([]);

    const withOnlyDisabledModels = configuration();
    withOnlyDisabledModels.providers[0] = {
      ...withOnlyDisabledModels.providers[0]!,
      models: [
        { ...withOnlyDisabledModels.providers[0]!.models[0]!, enabled: false },
      ],
    };
    expect(validateSettingsConfiguration(withOnlyDisabledModels)).toContainEqual(
      expect.objectContaining({
        section: "providers",
        path: "providers.provider.local.enabled",
        message: "An enabled provider must contain at least one enabled model.",
      }),
    );
  });

  it("requires MCP environment and header values to be credential references", () => {
    const value = configuration();
    value.mcpServers.push({
      id: "mcp.example",
      name: "Example",
      enabled: false,
      autoConnect: false,
      transport: {
        transport: "http",
        url: "https://example.test/mcp",
        headers: [
          {
            name: "Authorization",
            credentialRef: "credential.missing",
            field: "token",
          },
        ],
      },
    });
    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        section: "mcp",
        message: "Unknown credential reference credential.missing.",
      }),
    );
  });

  it("blocks invalid, reserved, and case-insensitively duplicated MCP HTTP targets", () => {
    const value = configuration();
    value.credentials.push({
      credentialRef: "credential.integration",
      label: "Integration token",
      kind: "token",
      fieldNames: ["token"],
      revision: 1,
      boundProviderId: null,
      boundEndpoint: null,
    });
    const binding = (name: string) => ({
      name,
      credentialRef: "credential.integration",
      field: "token",
    });
    value.mcpServers.push({
      id: "mcp.targets",
      name: "Target validation",
      enabled: false,
      autoConnect: false,
      transport: {
        transport: "http",
        url: "https://example.test/mcp",
        headers: [
          binding("X.Invalid"),
          binding("McP-PrOtOcOl-VeRsIoN"),
          binding("MCP-PARAM-Cursor"),
          binding("Authorization"),
          binding("authorization"),
          binding("X".repeat(129)),
        ],
      },
    });

    const parsed = settingsConfigurationV2Schema.parse(value);
    expect(parsed.mcpServers[0]!.transport).toEqual(value.mcpServers[0]!.transport);
    const messages = validateSettingsConfiguration(parsed).map(
      ({ message }) => message,
    );
    expect(messages).toEqual(
      expect.arrayContaining([
        expect.stringContaining("ASCII letters, digits, hyphens"),
        expect.stringContaining("reserved by the native MCP transport"),
        expect.stringContaining("header names are case-insensitive"),
      ]),
    );
    expect(
      messages.filter((message) =>
        message.includes("reserved by the native MCP transport"),
      ),
    ).toHaveLength(2);
  });

  it("blocks MCP STDIO targets the native consumer cannot use", () => {
    const value = configuration();
    value.credentials.push({
      credentialRef: "credential.integration",
      label: "Integration token",
      kind: "token",
      fieldNames: ["token"],
      revision: 1,
    });
    const binding = (name: string) => ({
      name,
      credentialRef: "credential.integration",
      field: "token",
    });
    value.mcpServers.push({
      id: "mcp.stdio-targets",
      name: "STDIO target validation",
      enabled: false,
      autoConnect: false,
      transport: {
        transport: "stdio",
        command: "bin/mcp-server",
        args: [],
        cwd: "relative/workspace",
        env: [
          binding("API-KEY"),
          binding("Token"),
          binding("token"),
          binding("X".repeat(129)),
        ],
      },
    });

    const messages = validateSettingsConfiguration(value).map(
      ({ message }) => message,
    );
    expect(messages).toEqual(
      expect.arrayContaining([
        expect.stringContaining("absolute or one bare command name from PATH"),
        expect.stringContaining("ASCII letters, digits, or underscores"),
        expect.stringContaining("cross-platform portability"),
      ]),
    );
  });

  it("treats direct external-agent bindings as one portable environment", () => {
    const value = configuration();
    value.credentials.push({
      credentialRef: "credential.integration",
      label: "Integration token",
      kind: "token",
      fieldNames: ["token"],
      revision: 1,
    });
    const binding = (name: string) => ({
      name,
      credentialRef: "credential.integration",
      field: "token",
    });
    value.externalAgents.push({
      id: "agent.codex",
      name: "Codex",
      adapter: "codex_app_server",
      enabled: false,
      connection: {
        transport: "stdio",
        command: "codex",
        args: ["app-server"],
        cwd: null,
        env: [binding("TOKEN")],
      },
      credentialBindings: [binding("token"), binding("API-KEY")],
      mcpServerIds: [],
      capabilities: {
        progress: true,
        continuation: false,
        cancellation: false,
        approvals: false,
      },
      configuration: {},
    });

    const messages = validateSettingsConfiguration(value).map(
      ({ message }) => message,
    );
    expect(messages).toEqual(
      expect.arrayContaining([
        expect.stringContaining("cross-platform portability"),
        expect.stringContaining("ASCII letters, digits, or underscores"),
        expect.stringContaining("ephemeral probe output"),
      ]),
    );
  });

  it("enforces the external-agent consumer's combined environment limit", () => {
    const value = configuration();
    value.credentials.push({
      credentialRef: "credential.integration",
      label: "Integration token",
      kind: "token",
      fieldNames: ["token"],
      revision: 1,
    });
    const binding = (name: string) => ({
      name,
      credentialRef: "credential.integration",
      field: "token",
    });
    value.externalAgents.push({
      id: "agent.bindings",
      name: "Bindings",
      adapter: "acp",
      enabled: false,
      connection: {
        transport: "stdio",
        command: "fixture-agent",
        args: [],
        cwd: null,
        env: Array.from({ length: 128 }, (_, index) =>
          binding(`CONNECTION_${index}`),
        ),
      },
      credentialBindings: Array.from({ length: 129 }, (_, index) =>
        binding(`ADAPTER_${index}`),
      ),
      mcpServerIds: [],
      capabilities: {
        progress: false,
        continuation: false,
        cancellation: false,
        approvals: false,
      },
      configuration: {},
    });

    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        section: "external_agents",
        message: expect.stringContaining("256-binding limit"),
      }),
    );

    value.externalAgents[0]!.credentialBindings.pop();
    expect(validateSettingsConfiguration(value)).toEqual([]);
  });

  it("matches the Codex probe's deterministic command grammar at Save", () => {
    const value = configuration();
    value.externalAgents.push({
      id: "agent.codex",
      name: "Codex",
      adapter: "codex_app_server",
      enabled: false,
      connection: {
        transport: "stdio",
        command: "codex",
        args: ["serve"],
        cwd: null,
        env: [],
      },
      credentialBindings: [],
      mcpServerIds: [],
      capabilities: {
        progress: false,
        continuation: false,
        cancellation: false,
        approvals: false,
      },
      configuration: {},
    });
    const connection = value.externalAgents[0]!.connection;
    if (connection.transport !== "stdio") throw new Error("STDIO fixture");

    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        message: expect.stringContaining("app-server subcommand"),
      }),
    );

    for (const args of [
      ["app-server", "--listen", "http://127.0.0.1:4500"],
      ["app-server", "--listen=http://127.0.0.1:4500"],
    ]) {
      connection.args = args;
      expect(validateSettingsConfiguration(value)).toContainEqual(
        expect.objectContaining({
          message: expect.stringContaining("only --listen stdio"),
        }),
      );
    }

    connection.args = ["app-server"];
    connection.command = "bin/codex";
    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        message: expect.stringContaining("one bare command name from PATH"),
      }),
    );

    connection.command = "codex";
    connection.cwd = "relative/workspace";
    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        message: expect.stringContaining("working directory must be absolute"),
      }),
    );

    connection.cwd = null;
    for (const args of [
      ["app-server", "--listen", "stdio"],
      ["app-server", "--listen=stdio://"],
    ]) {
      connection.args = args;
      expect(validateSettingsConfiguration(value)).toEqual([]);
    }
  });

  it("accepts application keys in nested freeform fields", () => {
    for (const key of [
      "apiKeyValue",
      "authHeader",
      "credentials",
      "credentialRef",
    ]) {
      const value = configuration();
      value.extensions = [{
        id: "extension.fixture",
        name: "Fixture extension",
        version: "1.0.0",
        status: "discovered",
        enabled: false,
        trustAccepted: false,
        manifestPath: "C:\\fixture\\extension.json",
        configuration: { public: { nested: { [key]: "must-not-persist" } } },
      }];
      expect(settingsDraftIssues(value, {})).toEqual([]);
    }
  });

  it("rejects credentials, query, and fragment in provider and integration URLs", () => {
    for (const baseUrl of [
      "https://user@example.test/v1",
      "https://user:password@example.test/v1",
      "https://example.test/v1?api_key=value",
      "https://example.test/v1#credential",
    ]) {
      const value = configuration();
      value.providers[0]!.baseUrl = baseUrl;
      expect(validateSettingsConfiguration(value)).toContainEqual(
        expect.objectContaining({
          section: "providers",
          message: expect.stringContaining(
            "without credentials, query, or fragment",
          ),
        }),
      );
    }

    const value = configuration();
    value.mcpServers.push({
      id: "mcp.unsafe",
      name: "Unsafe",
      enabled: false,
      autoConnect: false,
      transport: {
        transport: "http",
        url: "https://example.test/mcp?token=plaintext",
        headers: [],
      },
    });
    expect(validateSettingsConfiguration(value)).toContainEqual(
      expect.objectContaining({
        section: "mcp",
        message: expect.stringContaining(
          "without credentials, query, or fragment",
        ),
      }),
    );
  });

  it("accepts STDIO arguments and still rejects inactive runtime controls", () => {
    const value = configuration();
    value.mcpServers.push({
      id: "mcp.unsafe",
      name: "Unsafe",
      enabled: false,
      autoConnect: true,
      transport: {
        transport: "stdio",
        command: "/usr/bin/example",
        args: ["--auth-header=Bearer plaintext"],
        cwd: null,
        env: [],
      },
    });
    value.data.portableHistoryEnabled = true;
    const issues = validateSettingsConfiguration(value);
    expect(issues).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          section: "mcp",
          path: "mcpServers.mcp.unsafe.autoConnect",
        }),
        expect.objectContaining({ section: "data", path: "data" }),
      ]),
    );
    expect(
      issues.some((issue) => issue.path.startsWith("mcpServers.mcp.unsafe.transport.args")),
    ).toBe(false);
  });

  it("rejects a delegation policy the selected external-agent adapter cannot express", () => {
    const value = configuration();
    const agent = (adapter: string) => ({
      id: "agent.policy",
      name: "Policy",
      adapter,
      enabled: false,
      connection: {
        transport: "stdio" as const,
        command: "agent",
        args: [],
        cwd: null,
        env: [],
      },
      credentialBindings: [],
      mcpServerIds: [],
      capabilities: {
        progress: false,
        continuation: false,
        cancellation: false,
        approvals: false,
      },
      configuration: {},
    });

    // Each adapter refuses the other product's vocabulary.
    value.externalAgents.push({
      ...agent("codex_app_server"),
      permissionMode: "dontAsk" as const,
    });
    expect(validateSettingsConfiguration(value)).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          section: "external_agents",
          message: expect.stringContaining("cannot express permission mode dontAsk"),
        }),
      ]),
    );

    value.externalAgents[0] = {
      ...agent("claude_code"),
      permissionMode: "dontAsk" as const,
      reasoningEffort: "minimal",
    };
    expect(validateSettingsConfiguration(value)).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          section: "external_agents",
          message: expect.stringContaining(
            "does not accept reasoning effort minimal",
          ),
        }),
      ]),
    );

    // A mode and effort the adapter does accept save cleanly.
    value.externalAgents[0] = {
      ...agent("claude_code"),
      permissionMode: "auto" as const,
      reasoningEffort: "high",
      model: "sonnet",
    };
    expect(validateSettingsConfiguration(value)).toEqual([]);
  });

  it("blocks Settings values that installed adapters would ignore or reject", () => {
    const value = configuration();
    value.credentials.push({
      credentialRef: "credential.scoped",
      label: "Wrong field",
      kind: "token",
      fieldNames: ["token"],
      revision: 1,
      boundProviderId: "provider.local",
      boundEndpoint: value.providers[0]!.baseUrl,
    });
    value.providers[0]!.credentialRef = "credential.scoped";
    value.tools[0]!.credentialBindings = [
      {
        name: "TOKEN",
        credentialRef: "credential.scoped",
        field: "token",
      },
    ];
    value.mcpServers.push({
      id: "mcp.scoped",
      name: "Scoped",
      enabled: false,
      autoConnect: false,
      transport: {
        transport: "stdio",
        command: "fixture-mcp",
        args: [],
        cwd: null,
        env: [
          {
            name: "TOKEN",
            credentialRef: "credential.scoped",
            field: "token",
          },
        ],
      },
    });
    value.externalAgents.push({
      id: "agent.codex",
      name: "Codex",
      adapter: "codex_app_server",
      enabled: false,
      connection: {
        transport: "http",
        url: "https://agent.example/rpc",
        headers: [],
      },
      credentialBindings: [],
      mcpServerIds: ["mcp.scoped"],
      capabilities: {
        progress: false,
        continuation: false,
        cancellation: false,
        approvals: false,
      },
      configuration: { ignored: true },
    });

    expect(validateSettingsConfiguration(value)).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          section: "providers",
          message: expect.stringContaining("api_key"),
        }),
        expect.objectContaining({
          section: "tools",
          message: expect.stringContaining("do not consume"),
        }),
        expect.objectContaining({
          section: "mcp",
          message: expect.stringContaining("Provider-scoped"),
        }),
        expect.objectContaining({
          section: "external_agents",
          message: expect.stringContaining("only its local STDIO"),
        }),
        expect.objectContaining({
          section: "external_agents",
          message: expect.stringContaining("does not consume MCP"),
        }),
        expect.objectContaining({
          section: "external_agents",
          message: expect.stringContaining("does not consume adapter"),
        }),
      ]),
    );
  });

  it("accepts upload_image parameters and bounded per-workflow timeouts", () => {
    const tool = (
      timeoutSeconds?: number,
      valueKind = "upload_image",
    ) => ({
      id: "video-tool",
      name: "Video tool",
      description: "Creates a video.",
      workflowPath: "D:\\wf\\video.json",
      enabled: true,
      ...(timeoutSeconds === undefined ? {} : { timeoutSeconds }),
      parameters: [
        {
          name: "image",
          description: "Local image",
          valueKind,
          required: true,
          defaultValue: null,
          nodeId: "10",
          inputName: "image",
          choices: [],
        },
      ],
    });
    const value = configuration();
    value.comfyui.workflowTools = [tool(900) as never];
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);
    // Older tools omit timeoutSeconds and still parse, as do boundary values.
    value.comfyui.workflowTools = [tool() as never];
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);
    for (const timeoutSeconds of [30, 600, 3_600]) {
      value.comfyui.workflowTools = [tool(timeoutSeconds) as never];
      expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(true);
    }
    for (const timeoutSeconds of [29, 3_601, 600.5]) {
      value.comfyui.workflowTools = [tool(timeoutSeconds) as never];
      expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(false);
    }
    // Unknown parameter kinds stay rejected.
    value.comfyui.workflowTools = [tool(600, "upload_video") as never];
    expect(settingsConfigurationV2Schema.safeParse(value).success).toBe(false);
  });

  it("reports invalid ComfyUI endpoints and duplicate parameter names in the ComfyUI section", () => {
    const value = configuration();
    value.comfyui.endpoint = "ftp://user:secret@example.test/workflow?token=x#part";
    value.comfyui.workflowTools = [
      {
        id: "image-tool",
        name: "Image tool",
        description: "Creates an image.",
        workflowPath: "D:\\wf\\image.json",
        enabled: true,
        parameters: [
          {
            name: "prompt",
            description: "Prompt",
            valueKind: "string",
            required: true,
            defaultValue: null,
            nodeId: "6",
            inputName: "text",
            choices: [],
          },
          {
            name: "prompt",
            description: "Second prompt",
            valueKind: "string",
            required: false,
            defaultValue: null,
            nodeId: "7",
            inputName: "text",
            choices: [],
          },
        ],
      },
    ];

    expect(validateSettingsConfiguration(value)).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          section: "comfyui",
          path: "comfyui.endpoint",
        }),
        expect.objectContaining({
          section: "comfyui",
          path: "comfyui.workflowTools.image-tool.parameters.prompt",
          message: expect.stringContaining("unique"),
        }),
      ]),
    );
  });
});
