// Hands the microphone's samples to the page in blocks. Runs in the browser's audio thread, untouched by the bundler.
registerProcessor(
  "aoe-speech",
  class extends AudioWorkletProcessor {
    constructor() {
      super();
      this.block = new Float32Array(2048);
      this.filled = 0;
    }
    process(inputs) {
      for (const sample of inputs[0][0] ?? []) {
        this.block[this.filled++] = sample;
        if (this.filled === this.block.length) {
          this.port.postMessage(this.block);
          this.filled = 0;
        }
      }
      return true;
    }
  },
);
