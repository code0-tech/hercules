import type {PlainValue} from "@code0-tech/tucana/helpers";

/**
 * Prepares a handler's return value for `constructValue`, which rejects `undefined`.
 * Object fields that are `undefined` are left out (an unset optional field, as in JSON);
 * `undefined` inside an array becomes `null` so positions are kept.
 */
export function withoutUndefined(value: unknown): PlainValue {
    if (value === undefined || value === null) return null;
    if (Array.isArray(value)) return value.map(item => item === undefined ? null : withoutUndefined(item));
    if (typeof value === "object" && Object.getPrototypeOf(value) === Object.prototype) {
        const result: Record<string, PlainValue> = {};
        for (const [key, field] of Object.entries(value)) {
            if (field !== undefined) result[key] = withoutUndefined(field);
        }
        return result;
    }
    return value as PlainValue;
}
