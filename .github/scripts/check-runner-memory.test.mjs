import assert from 'node:assert/strict'
import { readdir, readFile } from 'node:fs/promises'
import test from 'node:test'
import { findRunnerMemoryTierViolations } from './check-runner-memory.mjs'

const workflowDirectory = new URL('../workflows/', import.meta.url)

test('every job in the fork Gitea workflows declares one supported memory tier', async () => {
  const filenames = (await readdir(workflowDirectory))
    .filter(filename => /^fork-.*\.ya?ml$/.test(filename))
    .sort()

  assert.ok(filenames.length > 0, 'Expected fork Gitea workflows')
  for (const filename of filenames) {
    const workflow = await readFile(new URL(filename, workflowDirectory), 'utf8')
    assert.deepEqual(findRunnerMemoryTierViolations(workflow, filename), [], filename)
  }
})

test('a job with no memory tier fails the guard', () => {
  const workflow = ['jobs:', '  check:', '    runs-on: rari'].join('\n')

  assert.match(
    findRunnerMemoryTierViolations(workflow, 'fixture.yml')[0],
    /job "check" must have exactly one memory tier in runs-on; found 0/,
  )
})

test('a job with multiple memory tiers fails the guard', () => {
  const workflow = ['jobs:', '  check:', '    runs-on: [rari, mem-4g, mem-8g]'].join('\n')

  assert.match(
    findRunnerMemoryTierViolations(workflow, 'fixture.yml')[0],
    /job "check" must have exactly one memory tier in runs-on; found 2/,
  )
})

test('a job with an unsupported memory tier fails the guard', () => {
  const workflow = ['jobs:', '  check:', '    runs-on: [rari, mem-16g]'].join('\n')

  assert.match(
    findRunnerMemoryTierViolations(workflow, 'fixture.yml')[0],
    /job "check" has unsupported memory tier "mem-16g"/,
  )
})

test('block style runner labels are checked', () => {
  const workflow = ['jobs:', '  check:', '    runs-on:', '      - rari', '      - mem-2g'].join(
    '\n',
  )

  assert.deepEqual(findRunnerMemoryTierViolations(workflow, 'fixture.yml'), [])
})

test('job keys with inline comments still require a memory tier', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    runs-on: [rari, mem-4g]',
    '  unguarded: # this job key must still be parsed',
    '    runs-on: rari',
  ].join('\n')

  assert.match(
    findRunnerMemoryTierViolations(workflow, 'fixture.yml').join('\n'),
    /job "unguarded" must have exactly one memory tier in runs-on; found 0/,
  )
})

test('block style runner labels separated by a comment are all checked', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    runs-on:',
    '      - rari',
    '      - mem-4g',
    '      # a comment does not end the runner list',
    '      - mem-8g',
  ].join('\n')

  assert.match(
    findRunnerMemoryTierViolations(workflow, 'fixture.yml').join('\n'),
    /job "check" must have exactly one memory tier in runs-on; found 2/,
  )
})
