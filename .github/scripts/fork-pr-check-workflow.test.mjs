import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import test from 'node:test'

const workflow = await readFile(new URL('../workflows/fork-pr-check.yml', import.meta.url), 'utf8')

test('uses the rari runner while keeping per-PR concurrency unchanged', () => {
  assert.match(workflow, /^    runs-on: \[rari, mem-8g\]$/m)
  assert.match(
    workflow,
    /concurrency:\n  group: \$\{\{ github\.workflow \}\}-\$\{\{ github\.event\.pull_request\.number \}\}\n  cancel-in-progress: true/,
  )
  assert.equal([...workflow.matchAll(/^\s*group:/gm)].length, 1)
})

test('job environment keys are unique', () => {
  const jobEnvironment = workflow.match(/^    env:\n([\s\S]*?)(?=^    steps:)/m)

  assert.ok(jobEnvironment, 'Missing job environment')
  const keys = [...jobEnvironment[1].matchAll(/^      ([A-Za-z_][A-Za-z0-9_-]*):/gm)].map(
    ([, key]) => key,
  )

  assert.ok(keys.length > 0, 'Missing job environment keys')
  assert.equal(new Set(keys).size, keys.length, 'Job environment keys must be unique')
})

test('installs JavaScript dependencies before the YAML-backed memory guard', () => {
  const installPosition = workflow.indexOf('      - name: Install JavaScript dependencies')
  const memoryTestPosition = workflow.indexOf('      - name: Test Gitea runner memory tiers')

  assert.ok(installPosition !== -1, 'Missing JavaScript dependency installation')
  assert.ok(memoryTestPosition !== -1, 'Missing runner memory tier test')
  assert.ok(installPosition < memoryTestPosition, 'Memory tier checks need the YAML package')
})

test('uses hash-addressed APT indexes with retries before package installation', () => {
  const aptConfigStep = workflow.match(
    /      - name: Configure APT index fetches\n([\s\S]*?)(?=      - name:|$)/,
  )
  assert.ok(aptConfigStep, 'Missing APT index configuration step')
  assert.match(aptConfigStep[1], /Acquire::By-Hash "force";/)
  assert.match(aptConfigStep[1], /Acquire::Retries "3";/)

  const aptConfigPosition = workflow.indexOf(aptConfigStep[0])
  const aptUpdatePosition = workflow.indexOf('sudo apt-get update')
  const playwrightInstallPosition = workflow.indexOf(
    'pnpm exec playwright install chromium --with-deps',
  )
  assert.ok(aptUpdatePosition !== -1, 'Missing APT update')
  assert.ok(playwrightInstallPosition !== -1, 'Missing Playwright dependency installation')
  assert.ok(aptConfigPosition < aptUpdatePosition, 'APT configuration must precede apt-get update')
  assert.ok(
    aptConfigPosition < playwrightInstallPosition,
    'APT configuration must precede Playwright dependencies',
  )
})

test('jemalloc E2E server build runs with one Cargo job', () => {
  const buildStep = workflow.match(
    /      - name: Build jemalloc E2E server\n([\s\S]*?)(?=      - name:|\s*$)/,
  )

  assert.ok(buildStep, 'Missing jemalloc E2E server build step')
  assert.match(buildStep[1], /        env:\n          CARGO_BUILD_JOBS: '1'\n/)
})

test('Rust tests link with mold', () => {
  const testStep = workflow.match(/      - name: Test Rust\n([\s\S]*?)(?=      - name:|\s*$)/)

  assert.ok(testStep, 'Missing Rust test step')
  assert.match(testStep[1], /run: cargo test -p rari --all-features/)
  assert.match(testStep[1], /env:\n          RUSTFLAGS: -C link-arg=-fuse-ld=mold\n/)
})
