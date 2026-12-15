/**
 * Bounded JSON Schema output-contract validation mirroring the native runtime
 * contract. It validates workflow-document shapes only; execution remains the
 * native authority's responsibility.
 */
import type { JsonObject, JsonValue } from "./workflow";

export const MAXIMUM_CONTRACT_NAME_BYTES = 128;
export const MAXIMUM_CONTRACT_SCHEMA_BYTES = 16 * 1024;
const MAXIMUM_SCHEMA_DEPTH = 32;
const MAXIMUM_SCHEMA_NODES = 2_048;
const MAXIMUM_PROPERTY_NAME_BYTES = 128;

const SCHEMA_TYPES = new Set([
  "null",
  "boolean",
  "object",
  "array",
  "number",
  "integer",
  "string",
]);

/** Validate a model_call outputContract (`"plan"` or a json_schema object). */
export function validateModelCallOutputContract(value: unknown): string | null {
  if (value === "plan") return null;
  return validateJsonSchemaContract(value);
}

/** Validate an agent final-output contract (json_schema object only). */
export function validateAgentOutputContract(value: unknown): string | null {
  if (value === "plan")
    return "agent outputContract must be a json_schema contract object; the plan contract is available on model_call nodes.";
  return validateJsonSchemaContract(value);
}

function isPlainObject(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function validName(name: unknown, maxBytes: number): name is string {
  if (typeof name !== "string") return false;
  if (name.trim().length === 0) return false;
  if (new TextEncoder().encode(name).length > maxBytes) return false;
  for (const char of name) {
    const code = char.codePointAt(0) ?? 0;
    if (code < 0x20 || code === 0x7f) return false;
  }
  return true;
}

function validateJsonSchemaContract(value: unknown): string | null {
  if (!isPlainObject(value))
    return "outputContract must be 'plan' or a json_schema contract object.";
  for (const key of Object.keys(value))
    if (key !== "kind" && key !== "name" && key !== "schema")
      return `json_schema outputContract accepts only kind, name, and schema; unknown key '${key}'.`;
  if (value.kind !== "json_schema")
    return 'outputContract kind must be "json_schema".';
  if (!validName(value.name, MAXIMUM_CONTRACT_NAME_BYTES))
    return `json_schema outputContract name must be a non-empty string of at most ${MAXIMUM_CONTRACT_NAME_BYTES} bytes without control characters.`;
  if (!isPlainObject(value.schema))
    return "json_schema outputContract schema must be a JSON object.";
  const encoded = new TextEncoder().encode(
    JSON.stringify(value.schema as JsonValue),
  ).length;
  if (encoded > MAXIMUM_CONTRACT_SCHEMA_BYTES)
    return `json_schema outputContract schema exceeds ${MAXIMUM_CONTRACT_SCHEMA_BYTES / 1024} KiB.`;
  let nodes = 0;
  return validateSchemaNode(value.schema, "$", 0, { nodes });
}

interface NodeBudget {
  nodes: number;
}

function validateSchemaNode(
  schema: unknown,
  path: string,
  depth: number,
  budget: NodeBudget,
): string | null {
  if (depth > MAXIMUM_SCHEMA_DEPTH)
    return `${path}: schema nesting exceeds ${MAXIMUM_SCHEMA_DEPTH} levels.`;
  budget.nodes += 1;
  if (budget.nodes > MAXIMUM_SCHEMA_NODES)
    return `schema exceeds the bound of ${MAXIMUM_SCHEMA_NODES} schema nodes.`;
  if (!isPlainObject(schema))
    return `${path}: schema must be a JSON object.`;
  for (const [keyword, value] of Object.entries(schema)) {
    const keywordPath = `${path}.${keyword}`;
    switch (keyword) {
      case "type":
        if (!validTypeKeyword(value))
          return `${keywordPath}: must be a supported type name or non-empty array of unique type names.`;
        break;
      case "properties": {
        if (!isPlainObject(value))
          return `${keywordPath}: must be an object.`;
        for (const [name, subschema] of Object.entries(value)) {
          if (!validName(name, MAXIMUM_PROPERTY_NAME_BYTES))
            return `${keywordPath}: property name must be non-empty and at most ${MAXIMUM_PROPERTY_NAME_BYTES} bytes without control characters.`;
          if (!isPlainObject(subschema))
            return `${keywordPath}.${name}: property schema must be a JSON object.`;
          const error = validateSchemaNode(
            subschema,
            `${keywordPath}.${name}`,
            depth + 1,
            budget,
          );
          if (error !== null) return error;
        }
        break;
      }
      case "required": {
        if (!Array.isArray(value))
          return `${keywordPath}: must be an array of property names.`;
        const seen = new Set<string>();
        for (const name of value) {
          if (!validName(name, MAXIMUM_PROPERTY_NAME_BYTES))
            return `${keywordPath}: entries must be non-empty strings of at most ${MAXIMUM_PROPERTY_NAME_BYTES} bytes without control characters.`;
          if (seen.has(name))
            return `${keywordPath}: property '${name}' is listed more than once.`;
          seen.add(name);
        }
        break;
      }
      case "additionalProperties":
        if (typeof value === "boolean") break;
        if (isPlainObject(value)) {
          const error = validateSchemaNode(
            value,
            keywordPath,
            depth + 1,
            budget,
          );
          if (error !== null) return error;
          break;
        }
        return `${keywordPath}: must be a boolean or a JSON Schema object.`;
      case "items": {
        if (!isPlainObject(value))
          return `${keywordPath}: must be a JSON Schema object.`;
        const error = validateSchemaNode(value, keywordPath, depth + 1, budget);
        if (error !== null) return error;
        break;
      }
      case "minItems":
      case "maxItems":
      case "minLength":
      case "maxLength":
        if (
          typeof value !== "number" ||
          !Number.isInteger(value) ||
          value < 0
        )
          return `${keywordPath}: must be a non-negative integer.`;
        break;
      case "enum":
        if (!Array.isArray(value) || value.length === 0)
          return `${keywordPath}: must be a non-empty array.`;
        break;
      case "const":
        break;
      case "minimum":
      case "maximum":
      case "exclusiveMinimum":
      case "exclusiveMaximum":
        if (typeof value !== "number" || !Number.isFinite(value))
          return `${keywordPath}: must be a number.`;
        break;
      default:
        return `${keywordPath}: unsupported JSON Schema keyword '${keyword}'.`;
    }
  }
  return null;
}

function validTypeKeyword(value: unknown): boolean {
  if (typeof value === "string") return SCHEMA_TYPES.has(value);
  if (!Array.isArray(value) || value.length === 0) return false;
  const seen = new Set<string>();
  for (const name of value) {
    if (typeof name !== "string" || !SCHEMA_TYPES.has(name)) return false;
    if (seen.has(name)) return false;
    seen.add(name);
  }
  return true;
}
