async function* readNdjsonLines(input) {
  const decoder = new StringDecoder3("utf8");
  const parts = [];
  function finish() {
    const line = parts.join("");
    parts.length = 0;
    return line.endsWith("\r") ? line.slice(0, -1) : line;
  }
  for await (const chunk of input) {
    const text = typeof chunk === "string" ? chunk : decoder.write(
      Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength)
    );
    let start = 0;
    for (let end = text.indexOf("\n"); end !== -1; end = text.indexOf("\n", start)) {
      parts.push(text.slice(start, end));
      yield finish();
      start = end + 1;
    }
    if (start < text.length) parts.push(text.slice(start));
  }
  const tail = decoder.end();
  if (tail) parts.push(tail);
  if (parts.length) yield finish();
}
