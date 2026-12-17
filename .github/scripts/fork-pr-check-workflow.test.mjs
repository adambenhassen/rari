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

test('uses the current pinned ci-browser image without runtime package or browser installation', () => {
  assert.match(
    workflow,
    /container:\n      image: registry\.tailaa4918\.ts\.net\/ci-runners\/ci-browser@sha256:c44db0745ef7e66922320b03015e8eaef826acf21cb5f7a5c3ca74ea66cec4e3/,
  )
  assert.doesNotMatch(workflow, /apt-get|playwright install/)
  assert.doesNotMatch(workflow, /archive\.ubuntu\.com|security\.ubuntu\.com|playwright\.dev/)
})

test('uses Bash for run commands inside the container', () => {
  assert.match(workflow, /^    defaults:\n      run:\n        shell: bash$/m)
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
