// @vitest-environment jsdom
import { useState } from "react";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { McpServersSection } from "./settings-v2/IntegrationSections";
import { ToolConfigurationEditor } from "./settings-v2/ToolConfigurationEditor";
import { ToolPluginLibrary } from "./settings-v2/ToolPluginLibrary";
import { ToolPluginsSection } from "./settings-v2/ToolPluginsSection";
import { nativeToolDefaults, nativeTools, findNativeTool, selectableTools } from "./toolRegistry";
import { type BuiltInToolConfiguration, type McpServerConfiguration, type SettingsV2Snapshot } from "./configuration";

afterEach(cleanup);

it("offers every bundled tool by default, mirroring the native default", () => {
  const defaults = nativeToolDefaults();
  expect(defaults).toHaveLength(nativeTools.length);
  expect(defaults.every(tool => tool.enabled)).toBe(true);
});

it("edits instructions, executable and limits through typed controls", () => {
  let latest: BuiltInToolConfiguration;
  function Editor() {
    const [tool, setTool] = useState(nativeToolDefaults().find(tool => tool.id === "tool.shell.host")!);
    latest = tool;
    return <ToolConfigurationEditor tool={tool} onChange={setTool} />;
  }
  render(<Editor />);
  fireEvent.change(screen.getByLabelText("Tool instructions"), { target: { value: "Run commands only when they help the task." } });
  fireEvent.change(screen.getByLabelText("Shell executable"), { target: { value: "C:\\Tools\\pwsh.exe" } });
  fireEvent.change(screen.getByLabelText("Approval mode"), { target: { value: "ask_for_approval" } });
  const field = findNativeTool("tool.shell.host")!.fields.find(field => field.key === "timeoutSeconds")!;
  fireEvent.change(screen.getByLabelText(field.label), { target: { value: "45" } });
  expect(latest!.options).toEqual({ instructions: "Run commands only when they help the task.", executable: "C:\\Tools\\pwsh.exe", approvalMode: "ask_for_approval" });
  expect(latest!.configuration.timeoutSeconds).toBe(45);
  fireEvent.click(screen.getByText("Restore plugin instructions"));
  expect(latest!.options?.instructions).toBeUndefined();
  expect(screen.getByLabelText("Tool instructions")).toHaveValue(findNativeTool("tool.shell.host")!.instructions);
  expect(screen.queryByLabelText(/JSON/)).toBeNull();
});

it("merges discovered MCP tools without overwriting overrides or another edited server", async () => {
  const base: McpServerConfiguration = { id: "mcp.test", name: "Test", enabled: true, autoConnect: false,
    transport: { transport: "http", url: "http://localhost:3100/mcp", headers: [] },
    tools: [{ name: "echo", description: "Old description", inputSchema: { type: "object" }, enabled: false,
      options: { instructions: "My guidance", approvalMode: "ask_for_approval" } }] };
  let finish!: (value: any) => void;
  const probe = vi.fn((server: McpServerConfiguration) => new Promise<any>(resolve => {
    finish = value => resolve({ ...value, draftFingerprint: JSON.stringify(server) });
  }));
  let latest: readonly McpServerConfiguration[] = [];
  function Editor() {
    const [servers, setServers] = useState<readonly McpServerConfiguration[]>([base, { ...base, id: "mcp.other", name: "Other", tools: [] }]);
    latest = servers;
    return <McpServersSection servers={servers} credentials={[]} onPickCommand={async () => null} onChange={setServers} onProbe={probe} />;
  }
  render(<Editor />);
  fireEvent.click(screen.getByRole("button", { name: "Refresh functions" }));
  fireEvent.change(screen.getAllByLabelText("Server name")[1], { target: { value: "Edited while discovering" } });
  finish({ ok: true, message: "Discovered", tools: [
    { name: "echo", description: "New description", inputSchema: { type: "object", properties: { text: { type: "string" } } }, enabled: true },
    { name: "read", description: "Read", inputSchema: { type: "object" }, enabled: true },
  ] });
  await waitFor(() => expect(latest[0].tools).toHaveLength(2));
  expect(latest[1].name).toBe("Edited while discovering");
  expect(latest[0].tools![0]).toMatchObject({ description: "New description", enabled: false, options: base.tools![0].options });
  expect(screen.getByText(/Connection successful/)).toBeVisible();
  // Authored references use the server name; the core resolves it to the local
  // server id when a pass freezes its exact tool identities.
  expect(
    selectableTools({ tools: [], mcpServers: latest }).filter(entry =>
      entry.value.startsWith("mcp://"),
    ),
  ).toEqual([{ value: "mcp://Test/read", label: "Test · read" }]);
  // A workspace that never configured a ComfyUI workflow tool gets no
  // ComfyUI entries; one that did gets its workflow tool plus the helpers.
  expect(selectableTools({ tools: [], mcpServers: [] }).map(entry => entry.value)).toEqual([]);
  expect(
    selectableTools({
      tools: [],
      mcpServers: [],
      comfyui: {
        endpoint: "http://127.0.0.1:8188/",
        installPath: null,
        launchArguments: [],
        autoStart: false,
        workflowFolder: null,
        workflowTools: [
          {
            id: "krea",
            name: "Krea",
            description: "",
            workflowPath: "D:\\krea.json",
            enabled: true,
            parameters: [],
          },
        ],
      },
    }).map(entry => entry.value),
  ).toEqual([
    "comfyui.list_node_types",
    "comfyui.get_workflow",
    "comfyui.free_memory",
    "comfyui.krea",
  ]);
});

it("the shared registry supplies every native tool and keeps MCP identifiers in the same selection list", () => {
  const tools = nativeToolDefaults().map(tool => ({ ...tool, enabled: true }));
  const ids = new Set(selectableTools({ tools, mcpServers: [] }).map(tool => tool.value));
  expect([...ids].sort()).toEqual(tools.map(tool => tool.id).sort());
  expect(ids.has("tool.skill")).toBe(true);
  // All defaults are the same values consumed by native Settings validation.
  for (const tool of tools) expect(tool.configuration).toEqual(findNativeTool(tool.id)!.configuration);
});

it("keeps discovered tool overrides when a new package manifest omits its optional tool catalog", () => {
  const original: McpServerConfiguration = { id: "plugin.echo", name: "Echo", enabled: true, autoConnect: false,
    transport: { transport: "http", url: "https://example.com/mcp", headers: [] },
    plugin: { manifestPath: "C:\\Plugins\\echo\\tool-plugin.json", version: "1.0", contentHash: "sha256:old" },
    tools: [{ name: "echo", description: "Echo", inputSchema: { type: "object" }, enabled: false,
      options: { instructions: "Keep my prompt", approvalMode: "ask_for_approval" } }] };
  const updated: McpServerConfiguration = { ...original, tools: [], enabled: false,
    plugin: { ...original.plugin!, version: "2.0", contentHash: "sha256:new" } };
  const snapshot = { toolPluginDirectory: "C:\\Plugins", toolPlugins: [{ path: updated.plugin!.manifestPath, server: updated, error: null }] } as SettingsV2Snapshot;
  const add = vi.fn();
  render(<ToolPluginLibrary snapshot={snapshot} servers={[original]} onAdd={add} onRefresh={async () => {}} />);
  fireEvent.click(screen.getByRole("button", { name: "Use updated plugin" }));
  expect(add).toHaveBeenCalledWith({ ...updated, tools: original.tools });
});

it("sources, installs, opens and removes plugin folders in plain language", async () => {
  const server: McpServerConfiguration = { id: "plugin.example", name: "Example plugin", enabled: false, autoConnect: false,
    transport: { transport: "stdio", command: "python", args: ["bridge.py"], env: [] },
    plugin: { manifestPath: "C:\\Plugins\\example\\tool-plugin.json", version: "1.0.0", contentHash: "sha256:abc" },
    tools: [] };
  const snapshot = { toolPluginDirectory: "C:\\Plugins", toolPlugins: [{ path: server.plugin!.manifestPath, server, error: null }] } as SettingsV2Snapshot;
  const install = vi.fn(async () => {});
  const open = vi.fn(async () => {});
  const remove = vi.fn(async () => {});
  render(<ToolPluginLibrary snapshot={snapshot} servers={[]} onAdd={() => {}} onRefresh={async () => {}}
    onInstall={install} onOpenFolder={open} onRemove={remove} />);
  expect(screen.getByText(/Not added yet/)).toBeVisible();
  expect(screen.queryByText(/manifest/i)).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Install plugin…" }));
  await waitFor(() => expect(install).toHaveBeenCalledTimes(1));
  const openButton = screen.getByRole("button", { name: "Open plugin folder" });
  await waitFor(() => expect(openButton).toBeEnabled());
  fireEvent.click(openButton);
  await waitFor(() => expect(open).toHaveBeenCalledTimes(1));
  const removeButton = screen.getByRole("button", { name: "Remove" });
  await waitFor(() => expect(removeButton).toBeEnabled());
  fireEvent.click(removeButton);
  await waitFor(() => expect(remove).toHaveBeenCalledWith("plugin.example"));
});

it("configures an added plugin completely inside the Tool Plugins tab", () => {
  const plugin: McpServerConfiguration = { id: "plugin.example", name: "Example plugin", enabled: false, autoConnect: false,
    transport: { transport: "stdio", command: "python", args: ["bridge.py", "--endpoint", "http://127.0.0.1:8188"], cwd: null, env: [] },
    plugin: { manifestPath: "C:\\Plugins\\example\\tool-plugin.json", version: "1.0.0", contentHash: "sha256:abc" },
    tools: [{ name: "example_status", description: "Status", inputSchema: { type: "object" }, enabled: true }] };
  const snapshot = { toolPluginDirectory: "C:\\Plugins", toolPlugins: [{ path: plugin.plugin!.manifestPath, server: plugin, error: null }] } as SettingsV2Snapshot;
  render(<ToolPluginsSection snapshot={snapshot} servers={[plugin]} credentials={[]}
    onPickCommand={async () => null} onChange={() => {}}
    onProbe={async () => ({ ok: false, message: "unavailable", draftFingerprint: "" })}
    onAdd={() => {}} onRefresh={async () => {}} />);
  // The package listing and its complete configuration share one tab.
  expect(screen.getByRole("heading", { name: "Plugins" })).toBeVisible();
  expect(screen.getByLabelText("Server name")).toHaveValue("Example plugin");
  expect(screen.getByRole("button", { name: "Connect and enable" })).toBeVisible();
  expect(screen.getByText("example_status")).toBeVisible();
  // Plugins are added from the library, not by a second "Add server" path.
  expect(screen.queryByRole("button", { name: "Add server" })).toBeNull();
});
