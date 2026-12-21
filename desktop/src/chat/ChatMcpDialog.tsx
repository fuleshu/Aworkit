import { useEffect, useId, useRef, useState } from "react";
import type {
  McpServerConfiguration,
  SettingsConfigurationV2,
  SettingsV2Snapshot,
} from "../workbench/configuration";
import {
  McpServersSection,
  type IntegrationProbeResult,
} from "../workbench/settings-v2/IntegrationSections";
import { mcpDraftFingerprint } from "../workbench/settings-v2/settingsDraft";
import {
  createSettingsV2CorePort,
  nextSettingsV2CommandId,
} from "../workbench/settingsV2Port";
import "./createProject.css";

/** Lets the user add or change MCP servers without leaving the Chat. */
export function ChatMcpDialog({
  pickCommand,
  onSaved,
  onCancel,
}: {
  readonly pickCommand?: () => Promise<string | null>;
  readonly onSaved: () => Promise<void> | void;
  readonly onCancel: () => void;
}): React.JSX.Element {
  const dialog = useRef<HTMLDialogElement>(null);
  const headingId = useId();
  const [port] = useState(() => createSettingsV2CorePort());
  const [snapshot, setSnapshot] = useState<SettingsV2Snapshot | null>(null);
  const [servers, setServers] = useState<McpServerConfiguration[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const previous =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    dialog.current?.showModal();
    return () => {
      if (previous?.isConnected) previous.focus({ preventScroll: true });
    };
  }, []);

  useEffect(() => {
    let active = true;
    void port
      .snapshot()
      .then((latest) => {
        if (!active) return;
        setSnapshot(latest);
        setServers(latest.settings.mcpServers);
      })
      .catch((failure: unknown) => {
        if (active) setError(failure instanceof Error ? failure.message : String(failure));
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [port]);

  const probe = async (
    server: McpServerConfiguration,
  ): Promise<IntegrationProbeResult> => {
    const fingerprint = mcpDraftFingerprint(server);
    const result = await port.probeMcp({ server, draftFingerprint: fingerprint });
    return {
      ok: result.protocolVersion !== "unavailable",
      message: `${result.message} (${result.latencyMillis} ms)`,
      draftFingerprint: result.draftFingerprint,
      tools: result.tools,
      details: [
        ...result.toolNames.map((name) => `Tool: ${name}`),
        ...result.resourceNames.map((name) => `Resource: ${name}`),
        ...result.promptNames.map((name) => `Prompt: ${name}`),
      ],
    };
  };

  const save = async () => {
    if (snapshot === null || saving) return;
    setSaving(true);
    setError(null);
    try {
      const settings: SettingsConfigurationV2 = {
        ...snapshot.settings,
        mcpServers: servers,
      };
      const receipt = await port.commit({
        commandId: nextSettingsV2CommandId(),
        expectedVersion: snapshot.version,
        settings,
      });
      if (!receipt.accepted) {
        throw new Error(receipt.reason ?? "The MCP server configuration was rejected.");
      }
      setSnapshot({ ...snapshot, version: receipt.currentVersion, settings });
      await onSaved();
      onCancel();
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
      setSaving(false);
    }
  };

  return (
    <dialog
      ref={dialog}
      className="workbench-dialog create-project-dialog chat-mcp-dialog"
      aria-labelledby={headingId}
      onCancel={(event) => {
        event.preventDefault();
        if (!saving) onCancel();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void save();
        }}
      >
        <header className="create-project-heading">
          <p className="eyebrow">MCP SERVERS</p>
          <h2 id={headingId}>MCP servers for this Chat</h2>
        </header>
        <p className="create-project-intro">
          Add or change MCP servers here and save. Enabled servers start immediately and their
          enabled functions are available in this Chat without a restart or a new Chat.
        </p>
        {loading ? (
          <p role="status">Loading MCP servers…</p>
        ) : snapshot === null ? null : (
          <McpServersSection
            servers={servers}
            credentials={snapshot.settings.credentials}
            onPickCommand={pickCommand ?? (async () => null)}
            onChange={(next) => setServers([...next])}
            onProbe={probe}
            intro="Add a server, connect and enable it, pick its functions, then save. Tools are enabled in this Chat immediately."
          />
        )}
        {error !== null && (
          <p className="create-project-error" role="alert">
            {error}
          </p>
        )}
        <div className="create-project-actions">
          <button
            className="primary-action"
            type="submit"
            disabled={loading || saving || snapshot === null}
            title="Save MCP server changes and enable them in this Chat"
          >
            {saving ? "Saving…" : "Save MCP servers"}
          </button>
          <button
            type="button"
            disabled={saving}
            title="Close without changing MCP servers"
            onClick={onCancel}
          >
            Cancel
          </button>
        </div>
      </form>
    </dialog>
  );
}
