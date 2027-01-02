import * as webStreams from "node:stream/web";

// A VM pool's jsdom window lacks the web streams that MSW and assistant-ui load.
for (const name of ["ReadableStream", "TransformStream", "WritableStream"] as const) {
  if (!(name in globalThis)) Object.assign(globalThis, { [name]: webStreams[name] });
}
