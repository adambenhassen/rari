import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { chmod, mkdir, mkdtemp, readFile, rm, stat, utimes, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

const justfile = new URL('../../justfile', import.meta.url)

const snapshotOutputs = [
  'RARI_SNAPSHOT.bin',
  'RARI_WORKER_SNAPSHOT.bin',
  'residual_lazy_sources.rs',
  'worker_residual_lazy_sources.rs',
]
const marker = '.generation-complete'
const sourceFiles = [
  'Cargo.toml',
  'Cargo.lock',
  'crates/rari/Cargo.toml',
  'crates/rari/src/runtime/ext/lazy.js',
  'tools/snapshot/Cargo.toml',
  'tools/snapshot/src/main.rs',
]

const cargoStub = `#!/usr/bin/env bash
set -eu
echo "$*" >> "$CARGO_LOG"
if [ "\${STUB_CARGO_FAIL:-0}" = 1 ]; then
  exit 1
fi
out="\${!#}"
mkdir -p "$out"
printf 'snapshot' > "$out/RARI_SNAPSHOT.bin"
printf 'worker snapshot' > "$out/RARI_WORKER_SNAPSHOT.bin"
printf 'pub static RESIDUAL_LAZY_ESM_SOURCES: &[(&str, &str)] = &[("lazy.js", "generated")];\\n' > "$out/residual_lazy_sources.rs"
printf 'pub static WORKER_RESIDUAL_LAZY_ESM_SOURCES: &[(&str, &str)] = &[("lazy.js", "generated")];\\n' > "$out/worker_residual_lazy_sources.rs"
`

async function recipeBody(name) {
  const lines = (await readFile(justfile, 'utf8')).split('\n')
  const start = lines.indexOf(`${name}:`)
  assert.notEqual(start, -1, `${name} recipe not found in justfile`)
  const body = []
  for (const line of lines.slice(start + 1)) {
    if (line !== '' && !line.startsWith('    ')) break
    body.push(line.startsWith('    ') ? line.slice(4) : '')
  }
  return body.join('\n')
}

async function makeFixture() {
  const root = await mkdtemp(join(tmpdir(), 'build-snapshot-repo-'))
  const toolDir = await mkdtemp(join(tmpdir(), 'build-snapshot-tools-'))
  for (const file of sourceFiles) {
    await mkdir(join(root, file, '..'), { recursive: true })
    await writeFile(join(root, file), `${file}\n`)
  }
  const bin = join(toolDir, 'bin')
  await mkdir(bin)
  await writeFile(join(bin, 'cargo'), cargoStub)
  await chmod(join(bin, 'cargo'), 0o755)
  const log = join(toolDir, 'cargo.log')
  await writeFile(log, '')
  const script = join(toolDir, 'build-snapshot.sh')
  await writeFile(script, await recipeBody('build-snapshot'))
  return { root, toolDir, bin, log, script }
}

function runBuildSnapshot(fixture, { cargoFails = false } = {}) {
  return spawnSync('bash', [fixture.script], {
    cwd: fixture.root,
    encoding: 'utf8',
    env: {
      ...process.env,
      PATH: `${fixture.bin}:${process.env.PATH}`,
      CARGO_LOG: fixture.log,
      STUB_CARGO_FAIL: cargoFails ? '1' : '0',
    },
  })
}

async function cargoCallCount(fixture) {
  const calls = await readFile(fixture.log, 'utf8')
  return calls.split('\n').filter(Boolean).length
}

async function setAge(fixture, files, secondsAgo) {
  const time = new Date(Date.now() - secondsAgo * 1000)
  for (const file of files) {
    try {
      await utimes(join(fixture.root, file), time, time)
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
    }
  }
}

const snapshotDir = 'crates/rari/snapshots'
const snapshotFiles = [...snapshotOutputs, marker].map(file => `${snapshotDir}/${file}`)

test('a retry after a failed rebuild regenerates the snapshot', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)

  // Make the sources newer than the completed build so the next run is stale.
  await setAge(fixture, snapshotFiles, 20)
  await setAge(fixture, sourceFiles, 10)

  const failed = runBuildSnapshot(fixture, { cargoFails: true })
  assert.notEqual(failed.status, 0, 'a failed generation must fail the recipe')

  const retry = runBuildSnapshot(fixture)
  assert.equal(retry.status, 0, retry.stderr)
  assert.match(retry.stdout, /Generating V8 snapshot/)
  assert.equal(await cargoCallCount(fixture), 3, 'retry must invoke the generator')
  assert.match(
    await readFile(join(fixture.root, snapshotDir, 'residual_lazy_sources.rs'), 'utf8'),
    /generated/,
  )
})

test('an interrupted rebuild leaves no completion marker behind', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)
  await setAge(fixture, snapshotFiles, 20)
  await setAge(fixture, sourceFiles, 10)

  runBuildSnapshot(fixture, { cargoFails: true })

  await assert.rejects(stat(join(fixture.root, snapshotDir, marker)), { code: 'ENOENT' })
})

test('an up-to-date snapshot is skipped without invoking the generator', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)

  const second = runBuildSnapshot(fixture)
  assert.equal(second.status, 0, second.stderr)
  assert.match(second.stdout, /V8 snapshot is up to date/)
  assert.equal(await cargoCallCount(fixture), 1)
})

test('a lockfile change alone regenerates the snapshot', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)

  // Only Cargo.lock is newer than the completed build. Every other source predates it.
  await setAge(
    fixture,
    sourceFiles.filter(file => file !== 'Cargo.lock'),
    30,
  )
  await setAge(fixture, snapshotFiles, 20)
  await setAge(fixture, ['Cargo.lock'], 10)

  const rebuild = runBuildSnapshot(fixture)
  assert.equal(rebuild.status, 0, rebuild.stderr)
  assert.match(rebuild.stdout, /Generating V8 snapshot/)
  assert.equal(await cargoCallCount(fixture), 2, 'a newer Cargo.lock must invoke the generator')
})

test('the placeholder recipe invalidates a completed snapshot', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)
  await writeFile(join(fixture.root, snapshotDir, marker), '')

  const placeholderScript = join(fixture.toolDir, 'placeholder.sh')
  await writeFile(placeholderScript, await recipeBody('ci-create-snapshot-placeholder'))
  const placeholder = spawnSync('bash', [placeholderScript], {
    cwd: fixture.root,
    encoding: 'utf8',
  })
  assert.equal(placeholder.status, 0, placeholder.stderr)

  await assert.rejects(stat(join(fixture.root, snapshotDir, marker)), { code: 'ENOENT' })
})

test('an empty worker snapshot alone regenerates both snapshots', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)
  await writeFile(join(fixture.root, snapshotDir, 'RARI_WORKER_SNAPSHOT.bin'), '')

  const rebuild = runBuildSnapshot(fixture)
  assert.equal(rebuild.status, 0, rebuild.stderr)
  assert.match(rebuild.stdout, /Generating V8 snapshot/)
  assert.equal(
    await cargoCallCount(fixture),
    2,
    'an empty worker snapshot must invoke the generator',
  )
})

test('a failed marker removal stops the recipe before the generator runs', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)
  // A directory cannot be removed with rm -f, so the invalidation step fails while the marker
  // still looks like a completed build to the -f check.
  const markerPath = join(fixture.root, snapshotDir, marker)
  await rm(markerPath)
  await mkdir(markerPath)

  const rebuild = runBuildSnapshot(fixture)
  assert.notEqual(rebuild.status, 0, 'a failed marker removal must fail the recipe')
  assert.equal(await cargoCallCount(fixture), 1, 'the generator must not run after a failed rm')
})

test('a failed staleness scan forces a rebuild', async () => {
  const fixture = await makeFixture()
  assert.equal(runBuildSnapshot(fixture).status, 0)
  await rm(join(fixture.root, 'tools/snapshot/src'), { recursive: true })

  const rebuild = runBuildSnapshot(fixture)
  assert.equal(rebuild.status, 0, rebuild.stderr)
  assert.match(rebuild.stdout, /Generating V8 snapshot/)
  assert.doesNotMatch(rebuild.stdout, /up to date/)
  assert.equal(await cargoCallCount(fixture), 2, 'an incomplete scan must invoke the generator')
})
