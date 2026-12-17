import {RuntimeError} from "../types";

/**
 * Error of a file call. `code` is the Aquila error code (`AQ-FILE-0003` for a rejection by Sagittarius),
 * `category` is the machine-readable reason, e.g. `storage_name_taken`, `storage_object_not_found`,
 * `storage_folder_not_found`, `storage_folder_not_empty`, `invalid_storage_path`.
 */
export class FileRuntimeError extends RuntimeError {
    category: string

    constructor(code: string, description?: string, category?: string) {
        super(code, description);
        this.category = category ?? "";
    }
}
