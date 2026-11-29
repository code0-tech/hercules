import {toJSONSchema, type ZodTypeAny} from "zod";
import type {PlainValue} from "@code0-tech/tucana/helpers";
import {zodToTs, printNode, createAuxiliaryTypeStore, type TypeOverrideMap} from "zod-to-ts";
import type {DefinitionDataTypeRule} from "@code0-tech/tucana/shared";

type JsonSchema = {
    pattern?: string;
    minimum?: number;
    maximum?: number;
};

interface RegisteredSchema {
    identifier: string;
    /** Type arguments written wherever the data type is referenced, e.g. `["TEXT"]` for `FILE<TEXT>`. */
    typeArguments: string[];
}

const schemaRegistry = new Map<ZodTypeAny, RegisteredSchema>();

/**
 * Register a schema as a named data type, so other type strings reference it by identifier.
 * A generic data type must pass its type arguments (e.g. `FILE` with `["TEXT"]`): flow
 * validation rejects a generic type referenced without them.
 */
export function registerSchema(schema: ZodTypeAny, identifier: string, typeArguments: string[] = []): void {
    schemaRegistry.set(schema, {identifier, typeArguments});
}

export function getRegisteredIdentifier(schema: ZodTypeAny): string | undefined {
    return schemaRegistry.get(schema)?.identifier;
}

function referenceNode(typescript: typeof import("typescript"), registered: RegisteredSchema) {
    const {factory} = typescript;
    const typeArguments = registered.typeArguments.map(argument =>
        factory.createTypeReferenceNode(factory.createIdentifier(argument))
    );
    return factory.createTypeReferenceNode(
        factory.createIdentifier(registered.identifier),
        typeArguments.length > 0 ? typeArguments : undefined
    );
}

function buildOverrides(skip: ZodTypeAny): TypeOverrideMap {
    const overrides: TypeOverrideMap = new Map();
    for (const [schema, registered] of schemaRegistry) {
        if (schema === skip) continue;
        overrides.set(schema as never, (typescript) => referenceNode(typescript, registered));
    }
    return overrides;
}

export function zodToTypeString(schema: ZodTypeAny): string {
    const self = schemaRegistry.get(schema);
    const selfIdentifier = self?.identifier;
    const auxiliaryTypeStore = createAuxiliaryTypeStore();
    let rootVisited = false;
    const {node} = zodToTs(schema, {
        auxiliaryTypeStore,
        overrides: buildOverrides(schema),
        overrideFunction: (candidate, typescript) => {
            if (candidate !== schema || selfIdentifier === undefined) return undefined;
            if (!rootVisited) {
                rootVisited = true;
                return undefined;
            }
            return referenceNode(typescript, self!);
        },
    });
    const type = printNode(node, {removeComments: true, omitTrailingSemicolon: true}).replace(/\s+/g, " ").trim();
    if (auxiliaryTypeStore.definitions.size > 0) {
        const subject = selfIdentifier ? `data type "${selfIdentifier}"` : "the schema";
        throw new Error(
            `Cannot generate a type string for ${subject}: it contains recursive schemas that cannot be inlined. ` +
            `Register each recursive schema as its own data type so it can be referenced by identifier.`
        );
    }
    return type;
}

/**
 * Convert a zod schema into a plain JSON schema object.
 *
 * `io` picks which side of a transforming schema is described: the input it accepts
 * or the output it produces. Cyclic schemas are emitted as `$ref`s rather than
 * rejected, so a self-referencing schema still converts.
 */
export function zodToJsonSchema(schema: ZodTypeAny, io: "input" | "output"): Record<string, PlainValue> {
    return toJSONSchema(schema, {cycles: "ref", io}) as Record<string, PlainValue>;
}

export function zodToRules(schema: ZodTypeAny): DefinitionDataTypeRule[] {
    const json = toJSONSchema(schema, {cycles: "ref"}) as JsonSchema;
    const rules: DefinitionDataTypeRule[] = [];
    if (json.pattern) {
        rules.push({config: {oneofKind: "regex", regex: {pattern: json.pattern}}});
    }
    if (json.minimum !== undefined && json.maximum !== undefined) {
        rules.push({config: {oneofKind: "numberRange", numberRange: {from: BigInt(json.minimum), to: BigInt(json.maximum)}}});
    }
    return rules;
}
