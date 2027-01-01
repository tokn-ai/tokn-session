const MAX_INPUT_LENGTH = 16 * 1024;

export type TerminalInputEvent =
  | { type: "submitted"; text: string }
  | { type: "cancelled" }
  | { type: "changed" };

export class TerminalInputEditor {
  #active = false;
  #decoder = new TextDecoder();
  #value = "";

  get active(): boolean {
    return this.#active;
  }

  get value(): string {
    return this.#value;
  }

  begin(): boolean {
    if (this.#active) {
      return false;
    }
    this.#active = true;
    this.#value = "";
    this.#decoder = new TextDecoder();
    return true;
  }

  feed(chunk: Uint8Array): TerminalInputEvent[] {
    if (!this.#active) {
      return [];
    }

    const events: TerminalInputEvent[] = [];
    let textBytes: number[] = [];
    const flushText = (): void => {
      if (textBytes.length === 0) {
        return;
      }
      const text = this.#decoder.decode(Uint8Array.from(textBytes), {
        stream: true
      });
      textBytes = [];
      if (text.length === 0 || this.#value.length >= MAX_INPUT_LENGTH) {
        return;
      }
      const remaining = MAX_INPUT_LENGTH - this.#value.length;
      let addition = "";
      for (const character of text) {
        if (addition.length + character.length > remaining) {
          break;
        }
        addition += character;
      }
      if (addition.length === 0) {
        return;
      }
      this.#value += addition;
      events.push({ type: "changed" });
    };

    for (const byte of chunk) {
      if (byte === 0x0a || byte === 0x0d) {
        flushText();
        const text = this.#value;
        this.#reset();
        events.push({ type: "submitted", text });
        break;
      }
      if (byte === 0x1b || byte === 0x03) {
        flushText();
        this.#reset();
        events.push({ type: "cancelled" });
        break;
      }
      if (byte === 0x08 || byte === 0x7f) {
        flushText();
        const characters = Array.from(this.#value);
        characters.pop();
        this.#value = characters.join("");
        events.push({ type: "changed" });
        continue;
      }
      if (byte >= 0x20) {
        textBytes.push(byte);
      }
    }
    if (this.#active) {
      flushText();
    }
    return events;
  }

  cancel(): void {
    if (this.#active) {
      this.#reset();
    }
  }

  #reset(): void {
    this.#active = false;
    this.#value = "";
    this.#decoder.decode();
    this.#decoder = new TextDecoder();
  }
}
