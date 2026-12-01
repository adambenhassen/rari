import { readdir, readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parse } from 'yaml'

const allowedMemoryTiers = new Set(['mem-1g', 'mem-2g', 'mem-4g', 'mem-8g'])

export function findRunnerMemoryTierViolations(workflow, filename) {
  let parsedWorkflow
  try {
    parsedWorkflow = parse(workflow)
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error)
    return [`${filename}: invalid YAML: ${detail}`]
  }

  if (!isMapping(parsedWorkflow) || !Object.hasOwn(parsedWorkflow, 'jobs')) {
    return [`${filename}: missing top-level jobs block`]
  }

  const jobs = parsedWorkflow.jobs
  if (!isMapping(jobs)) return [`${filename}: jobs block must be a mapping`]
  const jobEntries = Object.entries(jobs)
  if (jobEntries.length === 0) return [`${filename}: jobs block has no jobs`]

  const violations = []
  for (const [jobName, job] of jobEntries) {
    const runnerLabels = parseRunnerLabels(job?.['runs-on'])
    if (runnerLabels === null) {
      violations.push(
        `${filename}: job "${jobName}" must have runs-on as a string or list of strings`,
      )
      continue
    }

    const memoryTiers = runnerLabels.filter(label => /^mem-/i.test(label))
    if (memoryTiers.length !== 1) {
      violations.push(
        `${filename}: job "${jobName}" must have exactly one memory tier in runs-on; found ${memoryTiers.length}`,
      )
      continue
    }

    if (!allowedMemoryTiers.has(memoryTiers[0])) {
      violations.push(
        `${filename}: job "${jobName}" has unsupported memory tier "${memoryTiers[0]}"`,
      )
    }
  }

  return violations
}

function isMapping(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function parseRunnerLabels(runsOn) {
  if (typeof runsOn === 'string') return [runsOn]
  if (Array.isArray(runsOn) && runsOn.every(label => typeof label === 'string')) {
    return runsOn
  }
  return null
}

async function main() {
  const workflowDirectory = new URL('../workflows/', import.meta.url)
  const files = (await readdir(workflowDirectory))
    .filter(filename => /^fork-.*\.ya?ml$/.test(filename))
    .sort()

  if (files.length === 0) {
    console.error('No fork Gitea workflows found')
    process.exitCode = 1
    return
  }

  const violations = []
  for (const filename of files) {
    const workflow = await readFile(new URL(filename, workflowDirectory), 'utf8')
    violations.push(...findRunnerMemoryTierViolations(workflow, filename))
  }

  if (violations.length > 0) {
    console.error(violations.join('\n'))
    process.exitCode = 1
    return
  }

  console.log(
    `Checked every job in ${files.length} fork Gitea workflows; each has one supported memory tier.`,
  )
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main()
}
