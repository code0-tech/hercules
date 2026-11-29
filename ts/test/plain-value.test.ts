import {describe, expect, it} from "vitest";
import {constructValue} from "@code0-tech/tucana/helpers";
import {withoutUndefined} from "../src/internal/plain-value";

describe("withoutUndefined", () => {
    it("drops undefined object fields, also nested, so constructValue accepts the result", () => {
        const value = withoutUndefined([{Key: "a", ETag: "x", VersionId: undefined, nested: {gone: undefined, kept: 1}}]);

        expect(value).toEqual([{Key: "a", ETag: "x", nested: {kept: 1}}]);
        expect(() => constructValue(value)).not.toThrow();
    });

    it("keeps array positions by turning undefined items into null", () => {
        expect(withoutUndefined([1, undefined, "x"])).toEqual([1, null, "x"]);
    });

    it("maps a top-level undefined to null", () => {
        expect(withoutUndefined(undefined)).toBeNull();
    });
});
