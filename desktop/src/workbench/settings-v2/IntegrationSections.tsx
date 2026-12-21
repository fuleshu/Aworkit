import { McpServerSetup } from "./McpServerSetup";
import { useRef, useState } from "react";
import type {
  CredentialMetadataConfiguration,
  ExternalAgentConfiguration,
  ExternalAgentPermissionMode,
  ExtensionConfiguration,
  McpServerConfiguration,
  McpServerRuntimeStatus,
} from "../configuration";
import {
  EXTERNAL_AGENT_CLAUDE_REASONING_EFFORTS,
  EXTERNAL_AGENT_PERMISSION_MODES,
  EXTERNAL_AGENT_REASONING_EFFORTS,
} from "../configuration";
import {
  ConnectionEditor,
  CredentialBindingsEditor,
} from "./SettingsFields";
import {
  settingsRecordFingerprint,
} from "./settingsDraft";

/** Human labels for the adapters' own permission-mode vocabulary. */
const PERMISSION_MODE_LABELS: Readonly<Record<string, string>> = {
  never: "Never ask",
  approveForMe: "Approve for me (automatic review)",
  dangerouslyBypassApprovalsAndSandbox: "Bypass approvals and sandbox",
  dontAsk: "Do not ask (deny unknown)",
  acceptEdits: "Accept edits",
  auto: "Auto",
  plan: "Plan only",
  bypassPermissions: "Bypass permission checks",
};

export interface IntegrationProbeResult {
  readonly ok: boolean;
  readonly message: string;
  readonly draftFingerprint: string;
  readonly details?: readonly string[];
  readonly capabilities?: ExternalAgentConfiguration["capabilities"];
  readonly tools?: readonly import("../configuration").McpToolConfiguration[];
}

export function McpServersSection({
  servers,
  credentials,
  onPickCommand,
  onChange,
  onProbe,
  runtimeStatuses,
  onRestartServer,
  onStopServer,
  allowAdd = true,
  allowRemove = true,
  intro = "Enable a server to connect and load its functions, then save configuration. Select the server once in an Agent node to use all its enabled functions.",
  emptyText = "No MCP servers configured.",
}: {
  readonly servers: readonly McpServerConfiguration[];
  readonly credentials: readonly CredentialMetadataConfiguration[];
  readonly onPickCommand: () => Promise<string | null>;
  readonly onChange: (servers: readonly McpServerConfiguration[]) => void;
  readonly onProbe: (server: McpServerConfiguration) => Promise<IntegrationProbeResult>;
  readonly runtimeStatuses?: readonly McpServerRuntimeStatus[];
  readonly onRestartServer?: (serverId: string) => Promise<void> | void;
  readonly onStopServer?: (serverId: string) => Promise<void> | void;
  /** Plugin-backed connections are added from the plugin library, not here. */
  readonly allowAdd?: boolean;
  /** A plugin package is removed from the library, so its editor hides Remove. */
  readonly allowRemove?: boolean;
  readonly intro?: string;
  readonly emptyText?: string;
}): React.JSX.Element {
  const integrationCredentials = credentials.filter(isIntegrationCredential);
  const latestServers = useRef(servers);
  latestServers.current = servers;
  const addServer = () =>
    onChange([
      ...servers,
      {
        id: localId("mcp"),
        name: "MCP server",
        enabled: false,
        autoConnect: false,
        transport: {
          transport: "stdio",
          command: "",
          args: [],
          cwd: null,
          env: [],
        },
      },
    ]);
  return (
    <div className="settings-section-stack">
      <div className="section-heading-row">
        <p className="section-intro">{intro}</p>
        {allowAdd && (
          <button
            title="Add a secret-free MCP transport configuration"
            type="button"
            onClick={addServer}
          >
            Add server
          </button>
        )}
      </div>
      {servers.length === 0 ? (
        <p className="settings-empty">{emptyText}</p>
      ) : (
        <div className="settings-record-list">
          {servers.map((server, index) => {
            const updateServer = (next: McpServerConfiguration) => {
              const current = latestServers.current;
              const currentIndex = current.findIndex(entry => entry.id === server.id);
              if (currentIndex >= 0) onChange(replaceAt(current, currentIndex, next));
            };
            return (
            <section className="settings-record" key={server.id}>
              <RecordHeading
                id={server.id}
                name={server.name}
                onRemove={allowRemove ? () => {
                  onChange(removeAt(servers, index));
                } : undefined}
              />
              <div className="settings-grid two-columns">
                <TextField
                  id={`${server.id}-name`}
                  label="Server name"
                  title="Name shown for this MCP server in Settings and Agent workflow selection"
                  value={server.name}
                  onChange={(name) =>
                    updateServer({ ...server, name })
                  }
                />
              </div>
              {server.plugin && <p className="settings-field-help">Tool plugin version {server.plugin.version} · Plugin file {server.plugin.manifestPath}</p>}
              <ConnectionEditor
                id={server.id}
                value={server.transport}
                credentials={integrationCredentials}
                showWorkingDirectory
                onPickCommand={onPickCommand}
                onChange={(transport) =>
                  updateServer({
                    ...server,
                    transport,
                    enabled: false,
                  })
                }
              />
              <McpServerSetup
                server={server}
                onChange={updateServer}
                onProbe={onProbe}
                runtimeStatus={runtimeStatuses?.find((status) => status.serverId === server.id)}
                onRestartServer={onRestartServer}
                onStopServer={onStopServer}
              />
            </section>
            );
          })}
        </div>
      )}
    </div>
  );
}

export function ExternalAgentsSection({
  agents,
  mcpServers,
  credentials,
  onChange,
  onProbe,
}: {
  readonly agents: readonly ExternalAgentConfiguration[];
  readonly mcpServers: readonly McpServerConfiguration[];
  readonly credentials: readonly CredentialMetadataConfiguration[];
  readonly onChange: (agents: readonly ExternalAgentConfiguration[]) => void;
  readonly onProbe: (agent: ExternalAgentConfiguration) => Promise<IntegrationProbeResult>;
}): React.JSX.Element {
  const integrationCredentials = credentials.filter(isIntegrationCredential);
  const [probes, setProbes] = useState<Readonly<Record<string, IntegrationProbeResult>>>({});
  const [probing, setProbing] = useState<string | null>(null);

  // A new connection is pre-filled, so the user never types a command, path,
  // model or credential. Everything optional hides under Advanced.
  const newAgent = (adapter: string): ExternalAgentConfiguration => ({
    id: localId("agent"),
    name: adapter === "claude_code" ? "Claude Code" : "Codex",
    adapter,
    enabled: false,
    connection: {
      transport: "stdio",
      command: adapter === "claude_code" ? "claude" : "codex",
      args: adapter === "claude_code" ? [] : ["app-server"],
      cwd: null,
      env: [],
    },
    credentialBindings: [],
    mcpServerIds: [],
    capabilities: emptyExternalAgentCapabilities(),
    configuration: {},
    permissionMode: undefined,
    model: undefined,
    reasoningEffort: undefined,
  });
  const addAgent = (adapter: string) => onChange([...agents, newAgent(adapter)]);

  return (
    <div className="settings-section-stack">
      <div className="section-heading-row">
        <p className="section-intro">
          Connect an app once, then use it two ways: let the assistant call it
          as a delegation tool, or place an explicit External Agent step in a
          workflow. Choose the model and thinking on the workflow step, not here.
        </p>
        <div className="section-actions">
          <button
            type="button"
            title="Add a Codex connection"
            onClick={() => addAgent("codex_app_server")}
          >
            Add Codex
          </button>
          <button
            type="button"
            title="Add a Claude Code connection"
            onClick={() => addAgent("claude_code")}
          >
            Add Claude Code
          </button>
        </div>
      </div>
      {agents.length === 0 ? (
        <p className="settings-empty">
          No external agents connected. Add Codex or Claude Code to get started.
        </p>
      ) : (
        <div className="settings-record-list">
          {agents.map((agent, index) => {
            const draftFingerprint = settingsRecordFingerprint(agent);
            const probe = probes[agent.id];
            const currentProbe =
              probe?.draftFingerprint === draftFingerprint ? probe : undefined;
            const updateAgent = (next: ExternalAgentConfiguration) => {
              setProbes((current) => withoutRecord(current, agent.id));
              onChange(replaceAt(agents, index, next));
            };
            const productName =
              agent.adapter === "claude_code"
                ? "Claude Code"
                : agent.adapter === "codex_app_server"
                  ? "Codex"
                  : agent.name;
            const notReady = currentProbe?.ok === false;
            const hasLegacyCapabilityMetadata = Object.values(
              agent.capabilities,
            ).some(Boolean);
            const statusLabel = notReady
              ? "Not ready"
              : agent.enabled
                ? "Ready"
                : "Not connected";
            const statusTone =
              agent.enabled && !notReady ? "configured" : "disabled";
            // Check & connect proves the app is usable, then records the
            // connection. A failed check leaves it disconnected and shows why.
            const connect = () => {
              setProbing(agent.id);
              void onProbe(agent)
                .then((result) => {
                  // Connecting changes `enabled`, so re-key the evidence to the
                  // connected draft; otherwise the fresh result looks stale.
                  const next = { ...agent, enabled: result.ok };
                  onChange(replaceAt(agents, index, next));
                  setProbes((current) => ({
                    ...current,
                    [agent.id]: {
                      ...result,
                      draftFingerprint: settingsRecordFingerprint(next),
                    },
                  }));
                })
                .catch((failure: unknown) => {
                  const next = { ...agent, enabled: false };
                  onChange(replaceAt(agents, index, next));
                  setProbes((current) => ({
                    ...current,
                    [agent.id]: {
                      ok: false,
                      message:
                        failure instanceof Error
                          ? failure.message
                          : String(failure),
                      draftFingerprint: settingsRecordFingerprint(next),
                    },
                  }));
                })
                .finally(() => setProbing(null));
            };
            return (
              <section className="settings-record" key={agent.id}>
                <RecordHeading
                  id={agent.id}
                  name={agent.name}
                  onRemove={() => {
                    setProbes((current) => withoutRecord(current, agent.id));
                    onChange(removeAt(agents, index));
                  }}
                />
                <div className="connection-status">
                  <span className={`status ${statusTone}`}>{statusLabel}</span>
                  {currentProbe !== undefined && (
                    <span className="config-help">{currentProbe.message}</span>
                  )}
                </div>
                <button
                  id={`${agent.id}-connect`}
                  type="button"
                  disabled={probing === agent.id}
                  title="Find the app, check that it is usable, and connect it"
                  onClick={connect}
                >
                  {probing === agent.id ? "Checking..." : "Check & connect"}
                </button>
                  {currentProbe?.ok && currentProbe.capabilities !== undefined ? (
                    <div
                      className="capability-chips"
                      aria-label="Capabilities from current handshake"
                    >
                      {Object.entries(currentProbe.capabilities).map(
                        ([name, supported]) => (
                          <span
                            className={`status ${supported ? "configured" : "disabled"}`}
                            key={name}
                          >
                            {name}: {supported ? "yes" : "no"}
                          </span>
                        ),
                      )}
                    </div>
                  ) : (
                    <p className="field-warning">
                      No capabilities have been reported for this exact draft.
                      Run Check &amp; connect to obtain ephemeral evidence.
                    </p>
                  )}
                  <p className="field-warning">
                    Saved capability booleans are legacy compatibility metadata
                    and are never treated as negotiated evidence.
                  </p>
                  {hasLegacyCapabilityMetadata && (
                    <div className="field-warning" role="alert">
                      <div
                        className="capability-chips"
                        aria-label="Unsupported saved capability metadata"
                      >
                        {Object.entries(agent.capabilities).map(
                          ([name, supported]) => (
                            <span className="status disabled" key={name}>
                              {name}: {supported ? "saved true (ignored)" : "saved false"}
                            </span>
                          ),
                        )}
                      </div>
                      <button
                        id={`${agent.id}-clear-capabilities`}
                        title="Clear saved capability booleans that are not valid handshake evidence"
                        type="button"
                        onClick={() =>
                          updateAgent({
                            ...agent,
                            capabilities: emptyExternalAgentCapabilities(),
                          })
                        }
                      >
                        Clear unsupported capability metadata
                      </button>
                    </div>
                  )}                {(agent.adapter === "codex_app_server" ||
                  agent.adapter === "claude_code") && (
                  <label
                    className="settings-field"
                    htmlFor={`${agent.id}-permission`}
                  >
                    While {productName} works on a delegated task, may it make
                    changes without asking you?
                    <select
                      id={`${agent.id}-permission`}
                      title="Plain-language permission choice; the exact non-interactive mode is under Advanced."
                      value={agent.permissionMode ?? ""}
                      onChange={(event) => {
                        const value = event.target.value;
                        updateAgent({
                          ...agent,
                          ...(value === ""
                            ? { permissionMode: undefined }
                            : {
                                permissionMode:
                                  value as ExternalAgentPermissionMode,
                              }),
                        });
                      }}
                    >
                      <option value="">Product default</option>
                      {connectionPermissionOptions(agent.adapter).map(
                        (option) => (
                          <option key={option.value} value={option.value}>
                            {option.label}
                          </option>
                        ),
                      )}
                    </select>
                  </label>
                )}                <details className="settings-record-details">
                  <summary>Advanced</summary>
                  <div className="settings-grid two-columns">
                    <TextField
                      id={`${agent.id}-name`}
                      label="Agent name"
                      title="Name shown for this connection"
                      value={agent.name}
                      onChange={(name) => updateAgent({ ...agent, name })}
                    />
                    <label
                      className="settings-field"
                      htmlFor={`${agent.id}-adapter`}
                    >
                      Adapter
                      <select
                        id={`${agent.id}-adapter`}
                        title="Lifecycle protocol adapter; Codex App Server is the first rich target and Claude Code is the local CLI path."
                        value={agent.adapter}
                        onChange={(event) => {
                          const adapter = event.target.value;
                          // A policy the new adapter cannot express is cleared
                          // to the adapter's own default instead of being kept.
                          const modes =
                            EXTERNAL_AGENT_PERMISSION_MODES[adapter] ?? [];
                          const efforts =
                            adapter === "claude_code"
                              ? EXTERNAL_AGENT_CLAUDE_REASONING_EFFORTS
                              : EXTERNAL_AGENT_REASONING_EFFORTS;
                          updateAgent({
                            ...agent,
                            adapter,
                            permissionMode:
                              agent.permissionMode !== undefined &&
                              modes.includes(agent.permissionMode)
                                ? agent.permissionMode
                                : undefined,
                            reasoningEffort:
                              agent.reasoningEffort !== undefined &&
                              efforts.includes(agent.reasoningEffort)
                                ? agent.reasoningEffort
                                : undefined,
                          });
                        }}
                      >
                        <option value="codex_app_server">Codex App Server</option>
                        <option value="claude_code">
                          Claude Code (local CLI)
                        </option>
                        {agent.adapter !== "codex_app_server" &&
                          agent.adapter !== "claude_code" && (
                            <option value={agent.adapter}>
                              {agent.adapter} (adapter not installed)
                            </option>
                          )}
                      </select>
                    </label>
                    <label
                      className="settings-field"
                      htmlFor={`${agent.id}-permission-mode`}
                    >
                      Permission mode
                      <select
                        id={`${agent.id}-permission-mode`}
                        title="Exact non-interactive policy; the plain question above maps to these values."
                        value={agent.permissionMode ?? ""}
                        onChange={(event) => {
                          const value = event.target.value;
                          updateAgent({
                            ...agent,
                            ...(value === ""
                              ? { permissionMode: undefined }
                              : {
                                  permissionMode:
                                    value as ExternalAgentPermissionMode,
                                }),
                          });
                        }}
                      >
                        <option value="">Product default</option>
                        {(
                          EXTERNAL_AGENT_PERMISSION_MODES[agent.adapter] ?? []
                        ).map((mode) => (
                          <option key={mode} value={mode}>
                            {PERMISSION_MODE_LABELS[mode]}
                          </option>
                        ))}
                      </select>
                    </label>
                    <TextField
                      id={`${agent.id}-model`}
                      label="Model"
                      title="Optional default. Leave empty to use the product's own selection; prefer setting the model on the workflow step."
                      value={agent.model ?? ""}
                      onChange={(model) =>
                        updateAgent({
                          ...agent,
                          ...(model.trim() === ""
                            ? { model: undefined }
                            : { model }),
                        })
                      }
                    />
                    <label
                      className="settings-field"
                      htmlFor={`${agent.id}-effort`}
                    >
                      Reasoning effort
                      <select
                        id={`${agent.id}-effort`}
                        title="Optional default reasoning effort. Leave empty to use the product's own selection; prefer setting it on the workflow step."
                        value={agent.reasoningEffort ?? ""}
                        onChange={(event) => {
                          const value = event.target.value;
                          updateAgent({
                            ...agent,
                            ...(value === ""
                              ? { reasoningEffort: undefined }
                              : {
                                  reasoningEffort:
                                    value as (typeof EXTERNAL_AGENT_REASONING_EFFORTS)[number],
                                }),
                          });
                        }}
                      >
                        <option value="">Product default</option>
                        {(agent.adapter === "claude_code"
                          ? EXTERNAL_AGENT_CLAUDE_REASONING_EFFORTS
                          : EXTERNAL_AGENT_REASONING_EFFORTS
                        ).map((effort) => (
                          <option key={effort} value={effort}>
                            {effort}
                          </option>
                        ))}
                      </select>
                    </label>
                  </div>
                  <ConnectionEditor
                    id={`${agent.id}-connection`}
                    value={agent.connection}
                    credentials={integrationCredentials}
                    allowedTransports={["stdio"]}
                    onChange={(connection) =>
                      updateAgent({ ...agent, connection })
                    }
                  />
                  <CredentialBindingsEditor
                    id={`${agent.id}-credentials`}
                    label="Credential bindings"
                    bindings={agent.credentialBindings}
                    credentials={integrationCredentials}
                    onChange={(credentialBindings) =>
                      updateAgent({
                        ...agent,
                        credentialBindings: [...credentialBindings],
                      })
                    }
                  />
                  <fieldset className="settings-bindings">
                    <legend>MCP forwarding metadata (not consumed)</legend>
                    {mcpServers.map((server) => (
                      <Switch
                        key={server.id}
                        id={`${agent.id}-${server.id}`}
                        label={server.name}
                        title="Preserved metadata only: the installed handshake and runtime do not forward MCP servers"
                        checked={agent.mcpServerIds.includes(server.id)}
                        disabled
                        onChange={() => undefined}
                      />
                    ))}
                    {mcpServers.length === 0 && (
                      <p className="settings-empty">No MCP servers configured.</p>
                    )}
                    {agent.mcpServerIds.length > 0 && (
                      <button
                        type="button"
                        onClick={() => updateAgent({ ...agent, mcpServerIds: [] })}
                      >
                        Remove unsupported forwarding metadata
                      </button>
                    )}
                  </fieldset>

                  <ReadOnlyConfiguration
                    label="Adapter configuration (preserved, not consumed)"
                    value={agent.configuration}
                  />
                  {Object.keys(agent.configuration).length > 0 && (
                    <button
                      type="button"
                      onClick={() => updateAgent({ ...agent, configuration: {} })}
                    >
                      Clear unsupported adapter configuration
                    </button>
                  )}
                </details>
              </section>
            );
          })}
        </div>
      )}
    </div>
  );
}

export function ExtensionsSection({
  extensions,
  onChange,
  onDiscover,
  onRegister,
  registrationBlockedReason,
}: {
  readonly extensions: readonly ExtensionConfiguration[];
  readonly onChange: (
    update: (
      current: readonly ExtensionConfiguration[],
    ) => readonly ExtensionConfiguration[],
  ) => void;
  readonly onDiscover: () => Promise<ExtensionConfiguration | null>;
  readonly onRegister: (extension: ExtensionConfiguration) => Promise<void>;
  readonly registrationBlockedReason?: string;
}): React.JSX.Element {
  const [error, setError] = useState<string | null>(null);
  const [registering, setRegistering] = useState<string | null>(null);
  const discoverySequenceRef = useRef(0);
  const latestDiscoverySequenceByIdRef = useRef(new Map<string, number>());
  const discover = () => {
    const discoverySequence = ++discoverySequenceRef.current;
    const requestFingerprintsById = new Map(
      extensions.map((extension) => [
        extension.id,
        settingsRecordFingerprint(extension),
      ]),
    );
    setError(null);
    void onDiscover()
      .then((extension) => {
        if (extension === null) return;
        const latestSequence =
          latestDiscoverySequenceByIdRef.current.get(extension.id);
        if (
          latestSequence !== undefined &&
          latestSequence > discoverySequence
        )
          return;
        latestDiscoverySequenceByIdRef.current.set(
          extension.id,
          discoverySequence,
        );
        onChange((current) => {
          const requestFingerprint = requestFingerprintsById.get(
            extension.id,
          );
          if (requestFingerprint !== undefined) {
            const currentExtension = current.find(
              ({ id }) => id === extension.id,
            );
            if (
              currentExtension === undefined ||
              settingsRecordFingerprint(currentExtension) !==
                requestFingerprint
            )
              return current;
          }
          return reconcileDiscoveredExtension(current, extension);
        });
      })
      .catch((failure: unknown) =>
        setError(failure instanceof Error ? failure.message : String(failure)),
      );
  };
  return (
    <div className="settings-section-stack">
      <div className="section-heading-row">
        <p className="section-intro">
          Discovery reads and validates a manifest without executing it. Save the
          discovery before registering the local package. Registration verifies
          identity and integrity only; this build does not load, enable, or
          execute extension workflow code.
        </p>
        <button
          title="Choose and inspect an Aworkit extension manifest without executing its code"
          type="button"
          onClick={discover}
        >
          Discover manifest…
        </button>
      </div>
      {error !== null && <p className="field-error" role="alert">{error}</p>}
      {extensions.length === 0 ? (
        <p className="settings-empty">No extensions discovered.</p>
      ) : (
        <div className="settings-record-list">
          {extensions.map((extension) => (
            <section className="settings-record" key={extension.id}>
              <RecordHeading
                id={extension.id}
                name={extension.name}
                onRemove={
                  extension.status === "installed"
                    ? undefined
                    : () =>
                        onChange((current) =>
                          current.filter(({ id }) => id !== extension.id),
                        )
                }
              />
              <p>
                Version {extension.version} · <span className={`status ${extension.status}`}>{extension.status}</span>
              </p>
              <p className="settings-path">{extension.manifestPath}</p>
              {extension.entryPoint && (
                <p className="settings-path">Entry point: {extension.entryPoint}</p>
              )}
              {extension.contentHash && (
                <p className="settings-path">
                  {extension.status === "installed"
                    ? "Verified entry-point digest"
                    : "Declared content digest"}
                  : {extension.contentHash}
                </p>
              )}
              {extension.provenance && <p>{extension.provenance}</p>}
              {extension.compatibility && <p>Compatibility: {extension.compatibility}</p>}
              {extension.status === "discovered" && (
                <div className="provider-actions">
                  <button
                    disabled={
                      registering !== null || registrationBlockedReason !== undefined
                    }
                    title={
                      registrationBlockedReason ??
                      "Re-inspect this saved manifest, verify compatibility and the exact entry-point file digest, then register it while leaving it disabled and untrusted"
                    }
                    type="button"
                    onClick={() => {
                      setError(null);
                      setRegistering(extension.id);
                      void onRegister(extension)
                        .catch((failure: unknown) =>
                          setError(
                            failure instanceof Error
                              ? failure.message
                              : String(failure),
                          ),
                        )
                        .finally(() => setRegistering(null));
                    }}
                  >
                    {registering === extension.id
                      ? "Verifying…"
                      : "Register installed package"}
                  </button>
                </div>
              )}
              {extension.status === "installed" && (
                <p className="security-note">
                  Registration verified this package without executing it.
                  Extension enablement and execution are not available in this
                  build.
                </p>
              )}
              <div className="settings-inline-switches">
                <Switch
                  id={`${extension.id}-trust`}
                  label="I trust this code"
                  title="Record trust in the verified package metadata; this build still cannot load, enable, or execute its code"
                  checked={extension.trustAccepted}
                  disabled={extension.status !== "installed"}
                  onChange={(trustAccepted) =>
                    onChange((current) =>
                      current.map((item) =>
                        item.id === extension.id
                          ? {
                              ...item,
                              trustAccepted,
                              enabled: trustAccepted ? item.enabled : false,
                            }
                          : item,
                      ),
                    )
                  }
                />
                <Switch
                  id={`${extension.id}-enabled`}
                  label={unavailableExecutionLabel(extension.enabled)}
                  title={unavailableExecutionTitle("Extension", extension.enabled)}
                  checked={extension.enabled}
                  disabled={!extension.enabled}
                  onChange={(enabled) =>
                    onChange((current) =>
                      current.map((item) =>
                        item.id === extension.id
                          ? { ...item, enabled }
                          : item,
                      ),
                    )
                  }
                />
              </div>
              <ReadOnlyConfiguration
                label="Verified extension metadata (read-only)"
                value={extension.configuration}
              />
            </section>
          ))}
        </div>
      )}
    </div>
  );
}

function RecordHeading({
  id,
  name,
  onRemove,
}: {
  readonly id: string;
  readonly name: string;
  readonly onRemove?: () => void;
}): React.JSX.Element {
  return (
    <div className="settings-record-heading">
      <div>
        <h3>{name}</h3>
        <code>{id}</code>
      </div>
      {onRemove !== undefined && (
        <button
          aria-label={`Remove ${name}`}
          className="danger-action"
          title={`Remove ${name} from the settings draft`}
          type="button"
          onClick={onRemove}
        >
          Remove
        </button>
      )}
    </div>
  );
}

function TextField({
  id,
  label,
  title,
  value,
  onChange,
}: {
  readonly id: string;
  readonly label: string;
  readonly title: string;
  readonly value: string;
  readonly onChange: (value: string) => void;
}): React.JSX.Element {
  return (
    <label className="settings-field" htmlFor={id}>
      {label}
      <input
        id={id}
        title={title}
        type="text"
        value={value}
        onChange={(event) => onChange(event.target.value)}
      />
    </label>
  );
}

function Switch({
  id,
  label,
  title,
  checked,
  disabled = false,
  onChange,
}: {
  readonly id: string;
  readonly label: string;
  readonly title: string;
  readonly checked: boolean;
  readonly disabled?: boolean;
  readonly onChange: (checked: boolean) => void;
}): React.JSX.Element {
  return (
    <label className="switch-label" htmlFor={id}>
      <input
        checked={checked}
        disabled={disabled}
        id={id}
        title={title}
        type="checkbox"
        onChange={(event) => onChange(event.target.checked)}
      />
      {label}
    </label>
  );
}

function replaceAt<T>(values: readonly T[], index: number, value: T): T[] {
  return values.map((item, itemIndex) => (itemIndex === index ? value : item));
}

function removeAt<T>(values: readonly T[], index: number): T[] {
  return values.filter((_, itemIndex) => itemIndex !== index);
}

function reconcileDiscoveredExtension(
  current: readonly ExtensionConfiguration[],
  discovered: ExtensionConfiguration,
): readonly ExtensionConfiguration[] {
  const existingIndex = current.findIndex(({ id }) => id === discovered.id);
  if (existingIndex < 0) return [...current, discovered];
  if (current[existingIndex]?.status === "installed") return current;
  return current.flatMap((extension, index) => {
    if (extension.id !== discovered.id) return [extension];
    return index === existingIndex ? [discovered] : [];
  });
}

function withoutRecord<T>(
  values: Readonly<Record<string, T>>,
  id: string,
): Readonly<Record<string, T>> {
  if (!(id in values)) return values;
  const next = { ...values };
  delete next[id];
  return next;
}

function emptyExternalAgentCapabilities(): ExternalAgentConfiguration["capabilities"] {
  return {
    progress: false,
    continuation: false,
    cancellation: false,
    approvals: false,
  };
}

function isIntegrationCredential(
  credential: CredentialMetadataConfiguration,
): boolean {
  return (
    credential.boundProviderId == null && credential.boundEndpoint == null
  );
}

function ReadOnlyConfiguration({
  label,
  value,
}: {
  readonly label: string;
  readonly value: Readonly<Record<string, unknown>>;
}): React.JSX.Element {
  return (
    <details className="settings-record-details">
      <summary>{label}</summary>
      <p className="field-warning">
        This build preserves these non-secret values losslessly but does not
        send them to an extension or external-agent executor.
      </p>
      <pre>{JSON.stringify(value, null, 2)}</pre>
    </details>
  );
}

function localId(scope: string): string {
  const random = globalThis.crypto?.randomUUID?.().replaceAll("-", "");
  return `${scope}.${random ?? `${Date.now()}${Math.random().toString(16).slice(2)}`}`;
}

function unavailableExecutionLabel(enabled: boolean): string {
  return enabled
    ? "Disable non-executable legacy flag"
    : "Workflow execution not available";
}

function unavailableExecutionTitle(kind: string, enabled: boolean): string {
  return enabled
    ? `Turn off this legacy enabled flag; ${kind} workflow execution is not installed`
    : `Unavailable: this build has no ${kind.toLowerCase()} workflow executor`;
}

/** The one plain permission question, mapped to the adapter's own vocabulary. */
function connectionPermissionOptions(
  adapter: string,
): readonly { value: ExternalAgentPermissionMode; label: string }[] {
  if (adapter === "claude_code") {
    return [
      { value: "acceptEdits", label: "Yes, let it work" },
      { value: "plan", label: "No, look and report only" },
    ];
  }
  return [
    { value: "never", label: "Yes, let it work" },
    { value: "approveForMe", label: "Review changes first" },
  ];
}
