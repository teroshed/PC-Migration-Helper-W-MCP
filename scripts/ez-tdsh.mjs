import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const disabled = [
  'session-log-deepseek', 'session-telemetry-otel', 'otel', 'agent-instructions',
  'tool-plugin-manager', 'tool-working-directory', 'tool-bash', 'tool-pwsh', 'tool-jobs',
  'tool-fs', 'tool-fs-search', 'tool-skill', 'tool-subagent-control', 'tool-subagent-list-agents',
  'tool-subagent', 'tool-subagent-fork', 'tool-subagent-report', 'tool-agent-team', 'tool-workflow',
  'tool-todo', 'tool-goal', 'tool-web', 'mcp-resources', 'workspace-dependencies', 'skill-office',
  'goal-round-driver', 'llm-retry', 'plan-mode', 'tool-result-pruner', 'image-offload',
];
const provider = 'deepseek-account';
const maxTokens = 700;

async function run({ config, runtime, packet }) {
  const sandbox = await mkdtemp(join(runtime, 'tdsh-'));
  try {
    const cwd = join(sandbox, 'scope');
    const dshHome = join(sandbox, 'harness');
    await mkdir(cwd);
    await mkdir(dshHome);
    const patch = join(sandbox, 'question-profile.yml');
    const restrictions = disabled.map(id => '- id: ' + id + '\n  disabled: true\n').join('');
    await writeFile(patch, restrictions + '- id: credentials\n  config:\n    path: '
      + JSON.stringify(config.credentialsFile) + '\n    watch: false\n', { flag: 'wx' });

    for (const key of Object.keys(process.env)) {
      if (/^(?:OPENROUTER|OPENAI|ANTHROPIC|DEEPSEEK|GEMINI|GOOGLE)_API_KEY$/i.test(key)) delete process.env[key];
    }
    const env = { ...process.env, TEMP: sandbox, TMP: sandbox, DSH_MAX_TOKENS_AS_SUCCESS: 'false' };
    const { DeepSeekHarness } = await import(pathToFileURL(config.sdk).href);
    const harness = new DeepSeekHarness({
      dshBin: config.cli, profile: 'sdk', patches: [patch], dshHome, processCwd: cwd, cwd, env,
      provider, model: config.model, reasoningEffort: 'off', maxTokens,
      initializeTimeoutMs: 15_000, requestTimeoutMs: 22_000,
    });
    try {
      const result = await harness.run(JSON.stringify(packet));
      const events = result.events;
      const requests = events.filter(event => event.type === 'request/context');
      const headers = events.filter(event => event.type === 'request/header');
      const answers = events.filter(event => event.type === 'assistant/message');
      const endings = events.filter(event => event.type === 'turn/end');
      const route = headers[0]?.data?.header?.config;
      if (requests.length !== 1 || headers.length !== 1 || answers.length !== 1 || endings.length !== 1
        || events.some(event => event.type.startsWith('tool/'))
        || requests[0].data.provider !== provider || requests[0].data.model !== config.model
        || route?.provider !== provider || route?.model !== config.model
        || route?.maxTokens !== maxTokens || route?.reasoningEffort !== 'off'
        || endings[0].data.reason.kind !== 'completed'
        || !answers[0].data.message.content.every(block => block.type === 'text')
        || typeof result.finalResponse !== 'string' || Buffer.byteLength(result.finalResponse) > 8_192) {
        throw new Error('Unverified tdsh response');
      }
      return JSON.parse(result.finalResponse);
    } finally {
      await harness.close();
    }
  } finally {
    await rm(sandbox, { recursive: true, force: true });
  }
}

try {
  const chunks = [];
  let size = 0;
  for await (const chunk of process.stdin) {
    size += chunk.length;
    if (size > 40_960) throw new Error('Oversized request');
    chunks.push(chunk);
  }
  const reply = await run(JSON.parse(Buffer.concat(chunks).toString('utf8')));
  process.stdout.write(JSON.stringify(reply));
} catch {
  process.exitCode = 1;
}
