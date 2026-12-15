import { describe, expect, it } from "vitest";
import { nativeTools } from "./toolRegistry";
import type { WorkflowDocument } from "./workflow";
import { assessNativeWorkflow } from "./workflowExecution";

/** Exercise both workflow binding paths using the catalog shipped with the app. */
function workflow(toolId: string, type: "agent" | "tool"): WorkflowDocument {
  return {
    schemaVersion: 1,
    id: "workflow.tools",
    name: "Tool validation",
    nodes: [
      { id: "input.1", type: "input" },
      {
        id: `${type}.1`,
        type,
        configuration: type === "agent"
          ? { modelTierId: "tier:balanced", toolIds: [toolId] }
          : { toolId, parameters: {} },
      },
      { id: "output.1", type: "output" },
      { id: "wait.1", type: "wait" },
    ],
    edges: [
      { id: "input-work", source: "input.1", target: `${type}.1` },
      { id: "work-output", source: `${type}.1`, target: "output.1" },
      { id: "output-wait", source: "output.1", target: "wait.1" },
    ],
  };
}

describe("bounded loop admission", () => {
  const looped = (): WorkflowDocument => ({
    schemaVersion: 1,
    id: "workflow.loop",
    name: "Bounded loop",
    nodes: [
      { id: "input.1", type: "input" },
      {
        id: "loop.1",
        type: "loop",
        configuration: {
          exitCondition: { kind: "exists", path: "done" },
          maximumIterations: 4,
        },
      },
      { id: "parallel.1", type: "parallel" },
      { id: "wait.1", type: "wait" },
    ],
    edges: [
      { id: "input-loop", source: "input.1", target: "loop.1" },
      {
        id: "loop-body",
        source: "loop.1",
        target: "parallel.1",
        configuration: { route: "body" },
      },
      {
        id: "loop-exit",
        source: "loop.1",
        target: "wait.1",
        configuration: { route: "exit" },
      },
      {
        id: "loop-fallback",
        source: "loop.1",
        target: "wait.1",
        configuration: { route: "fallback" },
      },
      {
        id: "loop-feedback",
        source: "parallel.1",
        target: "loop.1",
        configuration: { route: "feedback" },
      },
    ],
  });

  it("admits a declared bounded loop", () => {
    expect(assessNativeWorkflow(looped())).toEqual({ executable: true, issues: [] });
  });

  it("requires the three frozen routes, one feedback edge and a bounded contract", () => {
    const missingRoute: WorkflowDocument = {
      ...looped(),
      edges: looped().edges.filter((edge) => edge.id !== "loop-exit"),
    };
    expect(
      assessNativeWorkflow(missingRoute).issues.some(
        (issue) => issue.code === "native_loop_routes",
      ),
    ).toBe(true);

    const noFeedback: WorkflowDocument = {
      ...looped(),
      edges: looped().edges.filter((edge) => edge.id !== "loop-feedback"),
    };
    expect(
      assessNativeWorkflow(noFeedback).issues.some(
        (issue) => issue.code === "native_loop_routes",
      ),
    ).toBe(true);

    const invalidBound = looped();
    const nodes = invalidBound.nodes.map((node) =>
      node.id === "loop.1"
        ? {
            ...node,
            configuration: {
              exitCondition: { kind: "always" },
              maximumIterations: 0,
            },
          }
        : node,
    );
    expect(
      assessNativeWorkflow({ ...invalidBound, nodes }).issues.some(
        (issue) =>
          issue.code === "native_node_configuration" &&
          issue.message.includes("maximum iterations"),
      ),
    ).toBe(true);
  });

  it("admits a loop that declares no bound, naming the choice as a warning", () => {
    const unbounded = looped();
    const nodes = unbounded.nodes.map((node) =>
      node.id === "loop.1"
        ? { ...node, configuration: { exitCondition: { kind: "exists", path: "done" } } }
        : node,
    );
    const result = assessNativeWorkflow({ ...unbounded, nodes });
    // Repeating until the exit condition holds is the author's decision, so it
    // is reported rather than blocked.
    expect(result.executable).toBe(true);
    expect(
      result.issues.some((issue) => issue.code === "native_loop_unbounded"),
    ).toBe(true);
  });

  it("still refuses a loop without an exit condition", () => {
    const noCondition = looped();
    const nodes = noCondition.nodes.map((node) =>
      node.id === "loop.1"
        ? { ...node, configuration: { maximumIterations: 4 } }
        : node,
    );
    const result = assessNativeWorkflow({ ...noCondition, nodes });
    expect(result.executable).toBe(false);
    expect(
      result.issues.some(
        (issue) =>
          issue.code === "native_node_configuration" &&
          issue.message.includes("exitCondition"),
      ),
    ).toBe(true);
  });
});

describe.each(["agent", "tool"] as const)("%s tool validation", (type) => {
  it.each(nativeTools.filter(entry => type === "agent" || entry.activation !== "automatic_context").map(({ id }) => id))("accepts bundled executor %s", (id) => {
    expect(assessNativeWorkflow(workflow(id, type))).toEqual({ executable: true, issues: [] });
  });

  it("allows unavailable tools so runtime can warn and continue", () => {
    const result = assessNativeWorkflow(workflow("tool.uninstalled", type));
    expect(result).toEqual({ executable: true, issues: [] });
  });
});

it("explains that automatic context contributions belong on Agent nodes", () => {
  const result = assessNativeWorkflow(workflow("tool.workspace_instructions", "tool"));
  expect(result.executable).toBe(false);
  expect(result.issues.some(issue => issue.message.includes("automatic context plugins belong on Agent nodes"))).toBe(true);
});

function contractWorkflow(
  nodeType: "agent" | "model_call",
  configuration: Record<string, unknown>,
): WorkflowDocument {
  return {
    schemaVersion: 1,
    id: "workflow.contract",
    name: "Contract validation",
    nodes: [
      { id: "input.1", type: "input" },
      { id: "work.1", type: nodeType, configuration: configuration as never },
      { id: "output.1", type: "output" },
      { id: "wait.1", type: "wait" },
    ],
    edges: [
      { id: "e.1", source: "input.1", target: "work.1" },
      { id: "e.2", source: "work.1", target: "output.1" },
      { id: "e.3", source: "output.1", target: "wait.1" },
    ],
  };
}

const judgeContract = {
  kind: "json_schema",
  name: "judge_verdict",
  schema: {
    type: "object",
    properties: {
      overallScore: { type: "number", minimum: 0, maximum: 100 },
      hardVetoes: { type: "array", items: { type: "string" } },
    },
    required: ["overallScore", "hardVetoes"],
    additionalProperties: false,
  },
};

describe("freshContext and outputContract validation", () => {
  it("admits boolean freshContext and json_schema contracts on model_call and agent", () => {
    expect(
      assessNativeWorkflow(
        contractWorkflow("model_call", {
          modelTierId: "tier:balanced",
          freshContext: true,
          outputContract: "plan",
        }),
      ),
    ).toEqual({ executable: true, issues: [] });
    expect(
      assessNativeWorkflow(
        contractWorkflow("model_call", {
          modelTierId: "tier:balanced",
          freshContext: false,
          outputContract: judgeContract,
        }),
      ),
    ).toEqual({ executable: true, issues: [] });
    expect(
      assessNativeWorkflow(
        contractWorkflow("agent", {
          modelTierId: "tier:balanced",
          toolIds: [],
          freshContext: true,
          outputContract: judgeContract,
        }),
      ),
    ).toEqual({ executable: true, issues: [] });
  });

  it("rejects non-boolean freshContext on both node types", () => {
    for (const nodeType of ["agent", "model_call"] as const) {
      for (const freshContext of ["true", 1, null, {}]) {
        const base =
          nodeType === "agent"
            ? { modelTierId: "tier:balanced", toolIds: [] }
            : { modelTierId: "tier:balanced" };
        const result = assessNativeWorkflow(
          contractWorkflow(nodeType, { ...base, freshContext }),
        );
        expect(result.executable).toBe(false);
        expect(
          result.issues.some((issue) => issue.message.includes("freshContext")),
        ).toBe(true);
      }
    }
  });

  it("rejects agent plan contracts and invalid contract schemas", () => {
    const agentPlan = assessNativeWorkflow(
      contractWorkflow("agent", {
        modelTierId: "tier:balanced",
        toolIds: [],
        outputContract: "plan",
      }),
    );
    expect(agentPlan.executable).toBe(false);
    expect(
      agentPlan.issues.some((issue) =>
        issue.message.includes("json_schema contract object"),
      ),
    ).toBe(true);

    const invalidContracts: unknown[] = [
      "other",
      { kind: "json_schema", name: "", schema: { type: "object" } },
      { kind: "json_schema", name: "x".repeat(129), schema: { type: "object" } },
      { kind: "json_schema", name: "x", schema: [] },
      {
        kind: "json_schema",
        name: "x",
        schema: {
          type: "object",
          properties: { a: { $ref: "https://example.invalid/a" } },
        },
      },
      {
        kind: "json_schema",
        name: "x",
        schema: { type: "object", pattern: "." },
      },
      {
        kind: "json_schema",
        name: "x",
        schema: { type: "bogus" },
      },
      {
        kind: "json_schema",
        name: "x",
        schema: { type: "array", items: { type: "string" }, minItems: -1 },
      },
    ];
    for (const outputContract of invalidContracts) {
      const result = assessNativeWorkflow(
        contractWorkflow("model_call", {
          modelTierId: "tier:balanced",
          outputContract,
        }),
      );
      expect(result.executable).toBe(false);
      expect(
        result.issues.some((issue) => issue.message.includes("outputContract")),
      ).toBe(true);
    }
  });

  it("validates numeric, length and alias predicates in conditions and loop exits", () => {
    const predicateWorkflow = (predicate: unknown): WorkflowDocument => ({
      schemaVersion: 1,
      id: "workflow.predicates",
      name: "Predicate validation",
      nodes: [
        { id: "input.1", type: "input" },
        {
          id: "cond.1",
          type: "condition",
          configuration: { predicate } as never,
        },
        { id: "output.1", type: "output" },
        { id: "wait.1", type: "wait" },
      ],
      edges: [
        { id: "e.1", source: "input.1", target: "cond.1" },
        {
          id: "e.2",
          source: "cond.1",
          target: "output.1",
          configuration: { route: "true" },
        },
        {
          id: "e.3",
          source: "cond.1",
          target: "wait.1",
          configuration: { route: "false" },
        },
      ],
    });
    const valid = {
      kind: "all",
      operands: [
        { kind: "gte", path: "overallScore", value: 88 },
        { kind: "length_eq", path: "hardVetoes", value: 0 },
        { kind: "ne", path: "status", value: "fail" },
        {
          kind: "any",
          operands: [
            { kind: "gt", path: "score", value: 1 },
            { kind: "lt", path: "score", value: 0 },
            { kind: "length_lte", path: "items", value: 2 },
          ],
        },
      ],
    };
    expect(assessNativeWorkflow(predicateWorkflow(valid))).toEqual({
      executable: true,
      issues: [],
    });
    const invalid: unknown[] = [
      { kind: "gte", path: "score", value: "88" },
      { kind: "gte", value: 88 },
      { kind: "length_eq", path: "items", value: -1 },
      { kind: "length_eq", path: "items", value: 1.5 },
      { kind: "all", operands: [] },
      { kind: "any", operands: [{ kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }, { kind: "always" }] },
    ];
    for (const predicate of invalid) {
      const result = assessNativeWorkflow(predicateWorkflow(predicate));
      expect(result.executable).toBe(false);
      expect(
        result.issues.some((issue) => issue.code === "native_condition"),
      ).toBe(true);
    }

    // A loop exit condition uses the same predicate validation.
    const loop = predicateWorkflow(valid);
    const loopDocument: WorkflowDocument = {
      ...loop,
      nodes: [
        { id: "input.1", type: "input" },
        {
          id: "loop.1",
          type: "loop",
          configuration: {
            exitCondition: { kind: "gte", path: "score", value: "not-a-number" },
            maximumIterations: 3,
          } as never,
        },
        { id: "parallel.1", type: "parallel" },
        { id: "wait.1", type: "wait" },
      ],
      edges: [
        { id: "e.1", source: "input.1", target: "loop.1" },
        {
          id: "e.2",
          source: "loop.1",
          target: "parallel.1",
          configuration: { route: "body" },
        },
        {
          id: "e.3",
          source: "loop.1",
          target: "wait.1",
          configuration: { route: "exit" },
        },
        {
          id: "e.4",
          source: "loop.1",
          target: "wait.1",
          configuration: { route: "fallback" },
        },
        {
          id: "e.5",
          source: "parallel.1",
          target: "loop.1",
          configuration: { route: "feedback" },
        },
      ],
    };
    expect(
      assessNativeWorkflow(loopDocument).issues.some(
        (issue) =>
          issue.code === "native_condition" &&
          issue.message.includes("numeric comparison value"),
      ),
    ).toBe(true);
  });
});
