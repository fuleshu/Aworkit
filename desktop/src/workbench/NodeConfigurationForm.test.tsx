// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { SettingsV2Snapshot } from "./configuration";
import { NodeConfigurationForm } from "./NodeConfigurationForm";
import {
  createEditor,
  selectWorkflowNode,
  updateSelectedNodeConfiguration,
  type JsonObject,
  type WorkflowDocument,
  type WorkflowEditorState,
} from "./workflow";
import { assessNativeWorkflow } from "./workflowExecution";

afterEach(cleanup);

describe("model node reasoning controls", () => {
  it("uses advertised effort values and writes node-scoped overrides", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(
      <NodeConfigurationForm
        configuration={{ modelTierId: "tier:balanced", toolIds: [] }}
        editable
        nodeType="agent"
        settings={settingsWithCapabilities([
          "reasoning",
          "reasoning_effort:low",
          "reasoning_effort:high",
          "thinking_toggle",
        ])}
        onChange={onChange}
      />,
    );

    const effort = screen.getByLabelText("Reasoning effort");
    expect(within(effort).getByRole("option", { name: "Low" })).toBeVisible();
    expect(within(effort).getByRole("option", { name: "High" })).toBeVisible();
    expect(within(effort).queryByRole("option", { name: "Medium" })).toBeNull();
    await user.selectOptions(effort, "high");
    expect(onChange).toHaveBeenCalledWith({ reasoningEffort: "high" });

    const thinking = screen.getByLabelText("Thinking");
    await user.selectOptions(thinking, "false");
    expect(onChange).toHaveBeenCalledWith({ enableThinking: false });
    await user.selectOptions(thinking, "");
    expect(onChange).toHaveBeenCalledWith({ enableThinking: null });
  });

  it("offers the compatible fallback set when the model API has no metadata", () => {
    render(
      <NodeConfigurationForm
        configuration={{ modelTierId: "tier:balanced" }}
        editable
        nodeType="model_call"
        settings={settingsWithCapabilities(["text", "tools"])}
        onChange={vi.fn()}
      />,
    );

    const effort = screen.getByLabelText("Reasoning effort");
    expect(within(effort).getByRole("option", { name: "None" })).toBeVisible();
    expect(within(effort).getByRole("option", { name: "Medium" })).toBeVisible();
    expect(within(effort).getByRole("option", { name: "Max" })).toBeVisible();
  });
});

function settingsWithCapabilities(
  capabilities: readonly string[],
): SettingsV2Snapshot {
  return {
    version: 1,
    schemaVersion: 2,
    providerHealth: [],
    settings: {
      providers: [
        {
          id: "provider.openai",
          name: "OpenAI compatible",
          kind: "openai_compatible",
          baseUrl: "http://localhost:8000/v1",
          enabled: true,
          credentialRef: null,
          configuration: {},
          models: [
            {
              id: "model.chat",
              name: "Chat",
              remoteId: "chat-model",
              enabled: true,
              capabilities: [...capabilities],
              parameters: {},
            },
          ],
        },
      ],
      modelTiers: [
        {
          id: "tier:balanced",
          name: "Balanced",
          kind: "standard",
          resolution: {
            strategy: "exact",
            target: { providerId: "provider.openai", modelId: "model.chat" },
          },
        },
      ],
      tools: [
        {
          id: "tool.subagent_codex",
          name: "Codex agent delegation",
          enabled: true,
          requiresProject: false,
          credentialBindings: [],
          configuration: {},
        },
        {
          id: "tool.subagent_claude_code",
          name: "Claude Code agent delegation",
          enabled: true,
          requiresProject: false,
          credentialBindings: [],
          configuration: {},
        },
        {
          id: "tool.files.read",
          name: "Read file",
          enabled: true,
          requiresProject: true,
          credentialBindings: [],
          configuration: {},
        },
      ],
      mcpServers: [],
    },
  } as unknown as SettingsV2Snapshot;
}

describe("external agent node controls", () => {
  it("offers only delegation tools and follows the selected product's effort levels", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    const form = (toolId: string) => (
      <NodeConfigurationForm
        configuration={{ toolId }}
        editable
        nodeType="external_agent"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />
    );
    const { rerender } = render(form("tool.subagent_codex"));

    const provider = screen.getByLabelText("Provider");
    expect(
      within(provider).getByRole("option", { name: "Codex agent delegation" }),
    ).toBeVisible();
    expect(
      within(provider).getByRole("option", {
        name: "Claude Code agent delegation",
      }),
    ).toBeVisible();
    expect(within(provider).queryByRole("option", { name: "Read file" })).toBeNull();
    await user.selectOptions(provider, "tool.subagent_claude_code");
    expect(onChange).toHaveBeenCalledWith({
      toolId: "tool.subagent_claude_code",
    });

    // Codex takes the full effort set; the Claude Code CLI does not.
    expect(
      within(screen.getByLabelText("Reasoning effort")).getByRole("option", {
        name: "minimal",
      }),
    ).toBeVisible();
    rerender(form("tool.subagent_claude_code"));
    const effort = screen.getByLabelText("Reasoning effort");
    expect(within(effort).queryByRole("option", { name: "minimal" })).toBeNull();
    expect(within(effort).queryByRole("option", { name: "xhigh" })).toBeVisible();
    await user.selectOptions(effort, "high");
    expect(onChange).toHaveBeenCalledWith({ reasoningEffort: "high" });
  });
});

describe("agent compaction overlay", () => {
  it("inherits unless set and writes only the keys the node declares", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    render(
      <NodeConfigurationForm
        configuration={{ modelTierId: "tier:balanced", toolIds: [] }}
        editable
        nodeType="agent"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />,
    );

    const automatic = screen.getByLabelText("Automatic compaction");
    expect(automatic).toHaveValue("");
    expect(screen.getByLabelText("Tool result character threshold")).toHaveValue(null);

    await user.selectOptions(automatic, "off");
    expect(onChange).toHaveBeenCalledWith({ compaction: { auto: false } });

    onChange.mockClear();
    fireEvent.change(screen.getByLabelText("Keep beginning characters"), {
      target: { value: "512" },
    });
    expect(onChange).toHaveBeenCalledWith({ compaction: { headChars: 512 } });

    // Returning a control to inherit removes its key, and an overlay with
    // nothing left is written as null so the node inherits the Chat policy.
    onChange.mockClear();
    await user.selectOptions(automatic, "");
    expect(onChange).toHaveBeenCalledWith({ compaction: null });
  });
});

describe("freshContext, outputContract and predicate controls", () => {
  it("writes the freshContext boolean toggle for model_call and agent", async () => {
    const user = userEvent.setup();
    for (const nodeType of ["model_call", "agent"] as const) {
      const onChange = vi.fn();
      const configuration: JsonObject =
        nodeType === "agent"
          ? { modelTierId: "tier:balanced", toolIds: [] }
          : { modelTierId: "tier:balanced" };
      const { unmount } = render(
        <NodeConfigurationForm
          configuration={configuration}
          editable
          nodeType={nodeType}
          settings={settingsWithCapabilities([])}
          onChange={onChange}
        />,
      );
      const toggle = screen.getByLabelText("Fresh context");
      expect(toggle).not.toBeChecked();
      expect(toggle.getAttribute("title")).toContain("isolated context");
      await user.click(toggle);
      expect(onChange).toHaveBeenCalledWith({ freshContext: true });
      unmount();
    }
  });

  it("selects plan or json_schema contracts and applies an edited schema object", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    const configuration = { modelTierId: "tier:balanced" };
    const { rerender } = render(
      <NodeConfigurationForm
        configuration={configuration}
        editable
        nodeType="model_call"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />,
    );
    const select = screen.getByLabelText("Output contract");
    expect(select).toHaveValue("");
    await user.selectOptions(select, "plan");
    expect(onChange).toHaveBeenCalledWith({ outputContract: "plan" });
    await user.selectOptions(select, "json_schema");
    expect(onChange).toHaveBeenCalledWith({
      outputContract: {
        kind: "json_schema",
        name: "output",
        schema: { type: "object" },
      },
    });

    onChange.mockClear();
    const contract = {
      kind: "json_schema",
      name: "judge_verdict",
      schema: {
        type: "object",
        properties: { overallScore: { type: "number" } },
        required: ["overallScore"],
      },
    };
    rerender(
      <NodeConfigurationForm
        configuration={{
          modelTierId: "tier:balanced",
          outputContract: contract,
        }}
        editable
        nodeType="model_call"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />,
    );
    const editor = screen.getByLabelText("Output contract JSON");
    expect((editor as HTMLTextAreaElement).value).toContain("judge_verdict");
    fireEvent.change(editor, {
      target: {
        value: JSON.stringify({
          ...contract,
          name: "updated_verdict",
        }),
      },
    });
    await user.click(screen.getByRole("button", { name: "Apply output contract" }));
    expect(onChange).toHaveBeenCalledWith({
      outputContract: { ...contract, name: "updated_verdict" },
    });
  });

  it("builds numeric and nested predicates while preserving unknown fields", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    const predicate = {
      kind: "gte",
      path: "overallScore",
      value: 88,
      custom: "keep-me",
    };
    const first = render(
      <NodeConfigurationForm
        configuration={{ predicate }}
        editable
        nodeType="condition"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />,
    );
    const operator = screen.getByLabelText("Operator");
    expect(operator).toHaveValue("gte");
    expect(operator.getAttribute("title")).toContain("predicate operator");
    expect(
      within(operator)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(
      expect.arrayContaining(["gte", "gt", "lte", "length_eq", "all", "any", "ne"]),
    );
    fireEvent.change(screen.getByLabelText("Value"), {
      target: { value: "91" },
    });
    expect(onChange).toHaveBeenCalledWith({
      predicate: { kind: "gte", path: "overallScore", value: 91, custom: "keep-me" },
    });
    onChange.mockClear();
    await user.selectOptions(operator, "length_eq");
    expect(onChange).toHaveBeenCalledWith({
      predicate: {
        kind: "length_eq",
        path: "overallScore",
        value: 88,
        custom: "keep-me",
      },
    });
    first.unmount();

    onChange.mockClear();
    const grouped = {
      kind: "all",
      operands: [
        { kind: "gte", path: "overallScore", value: 88 },
        { kind: "length_eq", path: "hardVetoes", value: 0 },
      ],
      custom: "group-keep",
    };
    render(
      <NodeConfigurationForm
        configuration={{ predicate: grouped }}
        editable
        nodeType="condition"
        settings={settingsWithCapabilities([])}
        onChange={onChange}
      />,
    );
    await user.click(screen.getByRole("button", { name: "Add operand" }));
    expect(onChange).toHaveBeenCalledWith({
      predicate: {
        ...grouped,
        operands: [...grouped.operands, { kind: "always" }],
      },
    });
    onChange.mockClear();
    const nestedOperators = screen.getAllByLabelText("Operator");
    await user.selectOptions(nestedOperators[2], "length_lte");
    expect(onChange).toHaveBeenCalledWith({
      predicate: {
        ...grouped,
        operands: [
          grouped.operands[0],
          { kind: "length_lte", path: "hardVetoes", value: 0 },
        ],
      },
    });
    onChange.mockClear();
    const removeButtons = screen.getAllByRole("button", {
      name: "Remove operand",
    });
    await user.click(removeButtons[0]);
    expect(onChange).toHaveBeenCalledWith({
      predicate: {
        ...grouped,
        operands: [grouped.operands[1]],
      },
    });
  });
});

describe("outputContract clearing", () => {
  const contract = {
    kind: "json_schema",
    name: "verdict",
    schema: {
      type: "object",
      properties: { overallScore: { type: "number" } },
      required: ["overallScore"],
    },
  };

  function contractEditor(
    nodeType: "model_call" | "agent",
    outputContract: unknown,
  ) {
    const configuration: JsonObject =
      nodeType === "agent"
        ? {
            modelTierId: "tier:balanced",
            toolIds: [],
            outputContract: outputContract as JsonObject,
          }
        : {
            modelTierId: "tier:balanced",
            outputContract: outputContract as JsonObject,
          };
    const document: WorkflowDocument = {
      schemaVersion: 1,
      id: "workflow.contract-clear",
      name: "Contract clearing",
      nodes: [
        { id: "input.1", type: "input" },
        { id: "work.1", type: nodeType, configuration },
        { id: "output.1", type: "output" },
        { id: "wait.1", type: "wait" },
      ],
      edges: [
        { id: "e.1", source: "input.1", target: "work.1" },
        { id: "e.2", source: "work.1", target: "output.1" },
        { id: "e.3", source: "output.1", target: "wait.1" },
      ],
    };
    let latest: WorkflowEditorState = selectWorkflowNode(
      createEditor(document),
      "work.1",
    );
    function Harness() {
      const [state, setState] = useState<WorkflowEditorState>(() =>
        selectWorkflowNode(createEditor(document), "work.1"),
      );
      latest = state;
      const node = state.document.nodes.find(({ id }) => id === "work.1");
      return (
        <NodeConfigurationForm
          configuration={(node?.configuration ?? {}) as JsonObject}
          editable
          nodeType={nodeType}
          settings={settingsWithCapabilities([])}
          onChange={(patch) =>
            setState((current) =>
              updateSelectedNodeConfiguration(current, patch),
            )
          }
        />
      );
    }
    render(<Harness />);
    return () => latest;
  }

  it.each([
    {
      nodeType: "model_call" as const,
      label: "Output contract",
      outputContract: "plan",
    },
    {
      nodeType: "model_call" as const,
      label: "Output contract",
      outputContract: contract,
    },
    {
      nodeType: "agent" as const,
      label: "Final output contract",
      outputContract: contract,
    },
  ])(
    "removes outputContract from $nodeType configuration when cleared",
    async ({ nodeType, label, outputContract }) => {
      const user = userEvent.setup();
      const latest = contractEditor(nodeType, outputContract);
      const select = screen.getByLabelText(label);
      expect(
        within(select).getByRole("option", { name: "Plain text (not set)" }),
      ).toBeVisible();
      await user.selectOptions(select, "");
      const state = latest();
      const node = state.document.nodes.find(({ id }) => id === "work.1");
      const configuration = node?.configuration as JsonObject;
      expect(configuration).toBeDefined();
      expect("outputContract" in configuration).toBe(false);
      expect(configuration.outputContract).toBeUndefined();
      expect(assessNativeWorkflow(state.document)).toEqual({
        executable: true,
        issues: [],
      });
    },
  );
});
