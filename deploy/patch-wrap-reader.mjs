import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";

// Keep the Bun bundle offsets intact. Refuse changes to the upstream reader
// until its decoder bindings and framing semantics have been reviewed.
const file = process.argv[2];
const image = readFileSync(file);
const marker = "async function* readNdjsonLines(input) {";
const start = image.indexOf(marker);
const end = image.indexOf("\n}", start) + 2;
const original = image.subarray(start, end);
const digest = createHash("sha256").update(original).digest("hex");
if (start < 0 || start !== image.lastIndexOf(marker) ||
    digest !== "2e1b02d298eb282ce88f4bb614ea39f030da17a657a97ef03c20987a03a16c9c") {
  throw new Error("Unexpected wrap CLI reader. Review the new payload before patching.");
}
const reader = readFileSync(new URL("./read-ndjson.js", import.meta.url));
if (reader.length > original.length) throw new Error("Reader exceeds embedded source span");
original.fill(0x20);
reader.copy(original);
writeFileSync(file, image);
