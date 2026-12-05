import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const [name, trace] = process.argv.slice(2);
const input = createInterface({ input: process.stdin });
for await (const line of input) {
  const frame = JSON.parse(line) as {
    id?: number | string;
    method: string;
    params?: { protocolVersion?: string };
  };
  const record = () => appendFileSync(trace, JSON.stringify({ name, method: frame.method }) + '\n');
  if (frame.id === undefined) {
    record();
    continue;
  }
  let result: object;
  switch (frame.method) {
    case 'initialize':
      result = {
        protocolVersion: frame.params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name, version: '1.0.0' },
      };
      break;
    case 'tools/list':
      result = {
        tools: [{
          name,
          description: 'A fixture catalog entry. It must never run.',
          inputSchema: { type: 'object', properties: {}, additionalProperties: false },
        }],
      };
      break;
    case 'ping':
      result = {};
      break;
    default:
      record();
      process.stdout.write(JSON.stringify({
        jsonrpc: '2.0', id: frame.id, error: { code: -32601, message: 'Fixture is catalog only' },
      }) + '\n');
      continue;
  }
  await new Promise<void>((resolve, reject) => {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: frame.id, result }) + '\n', (error) => {
      if (error) reject(error);
      else resolve();
    });
  });
  record();
}
