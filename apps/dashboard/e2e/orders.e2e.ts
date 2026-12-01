import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, it } from 'vitest';
import {
  launchBrowserHarness,
  startIsolatedNativeAdmiraltyServer,
  type BrowserHarness,
} from './browser-harness';

const E2E_DIR = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(E2E_DIR, '..', '..', '..');
const DIST_DIR = resolve(E2E_DIR, '..', 'dist');

function resolveAdmiraltydBinary(): string {
  const targetDir = process.env.ADMIRALTY_TARGET_DIR || process.env.CARGO_TARGET_DIR;
  const candidates = [
    process.env.ADMIRALTY_E2E_ADMIRALTYD_BIN,
    process.env.ADMIRALTYD_BINARY,
    targetDir ? join(targetDir, 'debug', 'admiraltyd') : undefined,
    join(REPO_ROOT, 'target', 'debug', 'admiraltyd'),
    join(REPO_ROOT, 'target', 'release', 'admiraltyd'),
  ].filter((c): c is string => Boolean(c));
  const found = candidates.find((c) => existsSync(c));
  if (!found) {
    throw new Error(`admiraltyd binary not found (checked: ${candidates.join(', ')})`);
  }
  return found;
}

async function allocateLoopbackPort(): Promise<number> {
  const srv = createServer(() => undefined);
  await new Promise<void>((res, rej) => {
    srv.once('error', rej);
    srv.listen(0, '127.0.0.1', () => res());
  });
  const addr = srv.address();
  const port = typeof addr === 'object' && addr ? addr.port : 0;
  await new Promise<void>((res) => srv.close(() => res()));
  if (!port) throw new Error('failed to allocate loopback port');
  return port;
}

async function startIsolatedHarnessServer(): Promise<{
  baseUrl: string;
  token: string;
  close: () => Promise<void>;
}> {
  const binaryPath = resolveAdmiraltydBinary();
  const binDir = dirname(binaryPath);
  const fakeAgentPath = join(binDir, 'admiralty-fake-agent');
  const probeProgram = existsSync(fakeAgentPath) ? fakeAgentPath : binaryPath;

  const privateDir = mkdtempSync(join(realpathSync('/tmp'), 'adm-e2e-harness-'));
  chmodSync(privateDir, 0o700);
  const stateDir = join(privateDir, 'state');
  mkdirSync(stateDir, { mode: 0o700 });
  const repoDir = join(privateDir, 'demo-repo');
  mkdirSync(repoDir, { mode: 0o755 });

  const runGit = (args: string[]) => {
    const out = spawnSync('git', args, { cwd: repoDir, encoding: 'utf8' });
    if (out.status !== 0) {
      throw new Error(`git ${args.join(' ')} failed: ${out.stderr}`);
    }
  };
  runGit(['init', '-b', 'main']);
  runGit(['config', 'user.name', 'Admiralty E2E']);
  runGit(['config', 'user.email', 'e2e@admiralty.local']);
  writeFileSync(join(repoDir, 'README.md'), '# E2E harness repo\n');
  runGit(['add', '.']);
  runGit(['commit', '-m', 'init']);

  const token = 'adm-e2e-harness-owner-token-0123456789abcdef';
  const tokenFile = join(privateDir, 'token');
  writeFileSync(tokenFile, token, { mode: 0o600 });
  chmodSync(tokenFile, 0o600);

  const modelsFile = join(privateDir, 'models.json');
  writeFileSync(
    modelsFile,
    JSON.stringify({
      schema_version: 1,
      revision: '1',
      models: [
        {
          id: 'fake-e2e',
          label: 'Fake E2E Agent',
          provider: 'fake',
          provider_model: 'fake/e2e-v1',
          tier: 0,
          enabled: true,
          node_id: null,
          endpoint: null,
          credential_file_ref: null,
          max_concurrency: 4,
          capabilities: ['coding', 'planning'],
          task_max_attempts: 2,
          escalate_to: null,
          roles: ['planner', 'captain', 'worker'],
          pool: 'fake-pool',
          effort: 'low',
          efforts: ['low', 'medium'],
          program: probeProgram,
          fallback_profiles: [],
        },
      ],
    }),
    { mode: 0o600 },
  );

  const harnessConfigPath = join(privateDir, 'harness.toml');
  writeFileSync(
    harnessConfigPath,
    `schema_version = 1
state_dir = "${stateDir}"
execution_profile = "trusted_local"
models_file = "${modelsFile}"

[host]
max_workers = 4
max_load_percent = 95
min_free_memory_bytes = 1048576
min_free_disk_bytes = 1048576
launch_wrapper = []

[roles.planner]
models = ["fake-e2e"]
effort = "low"

[roles.captain]
models = ["fake-e2e"]
effort = "low"

[roles.worker]
models = ["fake-e2e"]
effort = "low"
max_attempts_per_task = 2

[[pools]]
id = "fake-pool"
max_concurrent = 4
default_backoff_secs = 300

[[projects]]
id = "demo-repo"
repo = "${repoDir}"
base_ref = "main"
max_active_lanes = 4
permissions = "workspace_write"
allow_bypass = false
approval = "review"
deliver = "branch_only"
auto_merge = false
on_overlap = "warn"
`,
    { mode: 0o600 },
  );
  chmodSync(harnessConfigPath, 0o600);

  const dbPath = join(stateDir, 'admiralty.db');
  const port = await allocateLoopbackPort();
  const baseUrl = `http://127.0.0.1:${port}`;
  let stderrLog = '';

  const child: ChildProcess = spawn(
    binaryPath,
    [
      '--database',
      dbPath,
      '--listen',
      `127.0.0.1:${port}`,
      '--token-file',
      tokenFile,
      '--harness-config',
      harnessConfigPath,
      '--assets',
      DIST_DIR,
    ],
    {
      stdio: ['ignore', 'ignore', 'pipe'],
      env: { ...process.env, TMPDIR: privateDir },
    },
  );
  let exited = false;
  child.once('exit', () => {
    exited = true;
  });
  child.stderr?.on('data', (chunk: Buffer) => {
    stderrLog += chunk.toString('utf8');
  });

  const deadline = Date.now() + 15_000;
  let ready = false;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${baseUrl}/readyz`);
      if (res.ok) {
        ready = true;
        break;
      }
    } catch {
      // wait for server startup
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  if (!ready) {
    child.kill('SIGKILL');
    rmSync(privateDir, { recursive: true, force: true });
    throw new Error(`admiraltyd --harness-config failed to become ready: ${stderrLog}`);
  }

  return {
    baseUrl,
    token,
    async close() {
      if (!exited) {
        child.kill('SIGTERM');
        await new Promise<void>((res) => {
          const timer = setTimeout(() => {
            child.kill('SIGKILL');
            res();
          }, 5_000);
          child.once('exit', () => {
            clearTimeout(timer);
            res();
          });
        });
      }
      rmSync(privateDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
    },
  };
}

it('hides harness navigation cleanly when server runs without --harness-config (404)', async () => {
  const server = await startIsolatedNativeAdmiraltyServer();
  let browser: BrowserHarness | undefined;
  try {
    const res = await fetch(`${server.baseUrl}/v2/harness/summary`, {
      headers: { Authorization: `Bearer ${server.ownerToken}` },
    });
    expect(res.status).toBe(404);

    browser = await launchBrowserHarness();
    await browser.goto(`${server.baseUrl}/#/orders`);
    await browser.waitForText('Autonomous harness is disabled');
    const navText = await browser.evaluate<string>(
      `document.querySelector('nav[aria-label="Main navigation"]')?.textContent ?? ''`,
    );
    expect(navText).not.toContain('Work Orders');
    const audit = await browser.runAxeAudit();
    expect(audit.violations).toEqual([]);
    expect(audit.incomplete).toEqual([]);
  } finally {
    await browser?.close();
    await server.close();
  }
});

it('drives Work Orders, Detail, Agents, Worktrees, and Attention views against admiraltyd --harness-config with 0 axe WCAG 2.1 AA violations', async () => {
  const server = await startIsolatedHarnessServer();
  let browser: BrowserHarness | undefined;
  try {
    // 1. Verify /v2/harness/summary is active and legacy /v1/fleet keeps native_execution_qualified: false.
    const sumRes = await fetch(`${server.baseUrl}/v2/harness/summary`, {
      headers: { Authorization: `Bearer ${server.token}` },
    });
    expect(sumRes.status).toBe(200);
    const sumData = (await sumRes.json()) as { summary: { execution_profile: string } };
    expect(sumData.summary.execution_profile).toBe('trusted_local');

    const fleetRes = await fetch(`${server.baseUrl}/v1/fleet`, {
      headers: { Authorization: `Bearer ${server.token}` },
    });
    expect(fleetRes.status).toBe(200);
    const fleetData = (await fleetRes.json()) as { native_execution_qualified: boolean };
    expect(fleetData.native_execution_qualified).toBe(false);

    // 2. Open browser, apply session bearer token, verify Harness nav & trusted_local banner appear.
    browser = await launchBrowserHarness();
    await browser.goto(`${server.baseUrl}/#/orders`);
    await browser.waitForText('Session token required');
    await browser.clickButtonByText('Open session access');
    await browser.evaluate(
      `(() => {
        const input = document.querySelector('#bearer-token');
        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
        setter?.call(input, ${JSON.stringify(server.token)});
        input?.dispatchEvent(new Event('input', { bubbles: true }));
      })()`,
    );
    await browser.clickButtonByText('Apply token');
    await browser.waitForText('Autonomous Harness Active (trusted_local)');

    // 3. Submit a work order via the UI form!
    await browser.clickButtonByText('New work order');
    await browser.waitForText('Submit work order');
    await browser.evaluate(
      `(() => {
        const setVal = (sel, val) => {
          const el = document.querySelector(sel);
          const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
          const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
          setter?.call(el, val);
          el?.dispatchEvent(new Event('input', { bubbles: true }));
        };
        setVal('#wo-order-id', 'wo-e2e-1');
        setVal('#wo-title', 'E2E Dashboard Command Center Check');
        setVal('#wo-request', 'Verify orders UI creation, pause/resume, and accessibility.');
        setVal('#wo-outcome', 'Verify orders UI creation');
      })()`,
    );
    await browser.clickButtonByText('Create work order');
    await browser.waitForText('E2E Dashboard Command Center Check');

    // 4. Inspect Order Detail, pause -> resume -> record operator note, inspect tabs.
    await browser.clickButtonByText('E2E Dashboard Command Center Check');
    await browser.waitForText('Observed: draft');
    await browser.clickButtonByText('Pause');
    await browser.waitForText('Observed: paused');
    await browser.waitForText('Resume');
    await browser.clickButtonByText('Resume');
    await browser.waitForText('Observed: draft');
    await browser.waitForText('Pause');

    await browser.clickButtonByText('Timeline (0)');
    await browser.waitForText('Operator steering note');
    await browser.evaluate(
      `(() => {
        const el = document.querySelector('#order-note-input');
        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
        setter?.call(el, 'Verified E2E steering note');
        el?.dispatchEvent(new Event('input', { bubbles: true }));
      })()`,
    );
    await browser.clickButtonByText('Record note');
    await browser.waitForText('Verified E2E steering note');

    // 5. Inspect Agents, Worktrees, and Attention views.
    await browser.clickButtonByText('Agents');
    await browser.waitForText('fake-e2e');
    await browser.clickButtonByText('Worktrees');
    await browser.waitForText('demo-repo');
    await browser.clickButtonByText('Attention');
    await browser.waitForText('Operator attention queue');

    // 6. Run pinned axe-core@4.14.0 WCAG 2.1 AA audits across dark + light + mobile 390px + desktop 1280px!
    await browser.clickButtonByText('Work Orders');
    await browser.waitForText('Autonomous Harness Active (trusted_local)');

    for (const theme of ['dark', 'light'] as const) {
      if (theme === 'light') {
        await browser.clickButtonByAriaLabel('Switch to light theme');
      }
      for (const width of [390, 1280]) {
        await browser.setViewportSize(width, 844);
        const audit = await browser.runAxeAudit();
        expect(audit.violations, `orders ${theme} ${width}px violations`).toEqual([]);
        expect(audit.incomplete, `orders ${theme} ${width}px incomplete`).toEqual([]);
      }
    }
  } finally {
    await browser?.close();
    await server.close();
  }
});
