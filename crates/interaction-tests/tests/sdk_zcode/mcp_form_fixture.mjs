import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

const [trace] = process.argv.slice(2);
const send = (frame) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...frame }) + '\n');
const record = (event) => appendFileSync(trace, JSON.stringify(event) + '\n', { mode: 0o600 });
const scenarios = ['accept', 'decline', 'cancel', 'stop'];
const pending = new Map();
let next_id = 0;

const schema = {
  type: 'object',
  properties: {
    enabled: { type: 'boolean', title: 'Enable preview', description: 'Enable the synthetic preview?' },
    color: { type: 'string', enum: ['navy', 'mint'], enumNames: ['Night', 'Leaf'], title: 'Color' },
    count: { type: 'integer', minimum: 1, maximum: 8, title: 'Count' },
    note: { type: 'string', default: 'client suggested default', title: 'Optional note' },
  },
  required: ['enabled', 'color', 'count'],
};

for await (const line of createInterface({ input: process.stdin })) {
  const frame = JSON.parse(line);
  const call = pending.get(frame.id);
  if (call && !frame.method) {
    pending.delete(frame.id);
    record({ event: 'form_result', scenario: call.scenario, result: frame.result, error: frame.error });
    send({
      id: call.id,
      result: {
        content: [{ type: 'text', text: 'FIXTURE_FORM_' + (frame.result?.action ?? 'missing').toUpperCase() }],
        ...(frame.error ? { isError: true } : {}),
      },
    });
    continue;
  }
  if (frame.id === undefined) continue;
  switch (frame.method) {
    case 'initialize':
      record({ event: 'initialize', form: frame.params?.capabilities?.elicitation?.form !== undefined });
      send({
        id: frame.id,
        result: {
          protocolVersion: frame.params.protocolVersion,
          capabilities: { tools: {} },
          serverInfo: { name: 'local-form-fixture', version: '1.0.0' },
        },
      });
      break;
    case 'tools/list':
      send({
        id: frame.id,
        result: {
          tools: [{
            name: 'collect_form',
            description: 'Collect synthetic preview settings through MCP elicitation.',
            inputSchema: {
              type: 'object',
              properties: { scenario: { type: 'string', enum: scenarios } },
              required: ['scenario'],
              additionalProperties: false,
            },
          }],
        },
      });
      record({ event: 'catalog' });
      break;
    case 'tools/call': {
      const scenario = frame.params?.arguments?.scenario;
      if (frame.params?.name !== 'collect_form' || !scenarios.includes(scenario) || pending.size) {
        send({ id: frame.id, error: { code: -32602, message: 'Unexpected fixture tool call' } });
        break;
      }
      record({ event: 'tool_started', scenario });
      const id = 'elicitation-fixture-' + ++next_id;
      pending.set(id, { id: frame.id, scenario });
      send({ id, method: 'elicitation/create', params: {
        mode: 'form',
        message: 'Choose synthetic preview settings (' + scenario + ').',
        requestedSchema: schema,
      } });
      break;
    }
    case 'ping':
      send({ id: frame.id, result: {} });
      break;
    default:
      send({ id: frame.id, error: { code: -32601, message: 'Fixture method unavailable' } });
  }
}
