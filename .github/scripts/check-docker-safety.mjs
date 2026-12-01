import { readdir, readFile, stat } from 'node:fs/promises'
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'

const textExtensions = new Set(['.js', '.json', '.md', '.mjs', '.sh', '.ts', '.yml', '.yaml'])
const shellScriptExtensions = new Set(['.bash', '.sh', '.zsh'])
const shellAssignmentBuiltins = new Set(['declare', 'export', 'local', 'readonly', 'typeset'])
const shellComposeFileMutationCommands = new Set([
  ...shellAssignmentBuiltins,
  '.',
  'eval',
  'let',
  'source',
])
const shellCommandPrefixWords = new Set([
  '!',
  'do',
  'elif',
  'else',
  'if',
  'then',
  'time',
  'until',
  'while',
  '{',
  '}',
])
const composeFileNames = [
  'compose.yaml',
  'compose.override.yaml',
  'compose.yml',
  'compose.override.yml',
  'docker-compose.yaml',
  'docker-compose.override.yaml',
  'docker-compose.yml',
  'docker-compose.override.yml',
]
const composeSubcommands = new Set([
  'alpha',
  'attach',
  'build',
  'config',
  'convert',
  'cp',
  'create',
  'down',
  'events',
  'exec',
  'images',
  'kill',
  'logs',
  'ls',
  'pause',
  'port',
  'ps',
  'pull',
  'push',
  'restart',
  'rm',
  'run',
  'start',
  'stop',
  'top',
  'unpause',
  'up',
  'version',
  'wait',
  'watch',
])
const composeGlobalOptionsWithValue = new Set([
  '--ansi',
  '--context',
  '--env-file',
  '--host',
  '--log-level',
  '--parallel',
  '--profile',
  '--project-directory',
  '--project-name',
  '--progress',
  '-c',
  '-H',
  '-p',
])
const composeCommandOptionsWithValue = new Set([...composeGlobalOptionsWithValue, '--file', '-f'])
const dockerRootOptionsWithValue = new Set([
  '--config',
  '--context',
  '--host',
  '--log-level',
  '--tlscacert',
  '--tlscert',
  '--tlskey',
  '-c',
  '-H',
  '-l',
])
const dockerManagementGroupOptionsWithValue = new Set([...dockerRootOptionsWithValue, '--builder'])
const dockerRunOptionsWithValue = new Set([
  '--add-host',
  '--annotation',
  '--attach',
  '--blkio-weight',
  '--blkio-weight-device',
  '--cap-add',
  '--cap-drop',
  '--cgroup-parent',
  '--cgroupns',
  '--cpu-period',
  '--cpu-quota',
  '--cpu-rt-period',
  '--cpu-rt-runtime',
  '--cpu-shares',
  '--cpus',
  '--cpuset-cpus',
  '--cpuset-mems',
  '--detach-keys',
  '--device',
  '--device-cgroup-rule',
  '--device-read-bps',
  '--device-read-iops',
  '--device-write-bps',
  '--device-write-iops',
  '--dns',
  '--dns-option',
  '--dns-search',
  '--domainname',
  '--entrypoint',
  '--env',
  '--env-file',
  '--expose',
  '--gpus',
  '--group-add',
  '--health-cmd',
  '--health-interval',
  '--health-retries',
  '--health-start-period',
  '--health-timeout',
  '--hostname',
  '--ip',
  '--ip6',
  '--isolation',
  '--io-maxbandwidth',
  '--io-maxiops',
  '--ipc',
  '--kernel-memory',
  '--label',
  '--label-file',
  '--link',
  '--link-local-ip',
  '--log-driver',
  '--log-opt',
  '--mac-address',
  '--memory',
  '--memory-reservation',
  '--memory-swap',
  '--memory-swappiness',
  '--mount',
  '--name',
  '--network',
  '--network-alias',
  '--oom-score-adj',
  '--pid',
  '--pids-limit',
  '--platform',
  '--publish',
  '--pull',
  '--restart',
  '--runtime',
  '--security-opt',
  '--shm-size',
  '--stop-signal',
  '--stop-timeout',
  '--storage-opt',
  '--sysctl',
  '--tmpfs',
  '--ulimit',
  '--user',
  '--userns',
  '--uts',
  '--volume',
  '--volumes-from',
  '--workdir',
])
const dockerRunShortOptionsWithValue = new Set([
  '-a',
  '-c',
  '-e',
  '-h',
  '-l',
  '-m',
  '-p',
  '-u',
  '-v',
  '-w',
])
const dockerRunOptionsWithoutValue = new Set([
  '--detach',
  '--help',
  '--init',
  '--interactive',
  '--quiet',
  '--no-healthcheck',
  '--oom-kill-disable',
  '--privileged',
  '--publish-all',
  '--read-only',
  '--rm',
  '--sig-proxy',
  '--tty',
])
const dockerRunShortOptionsWithoutValue = new Set(['d', 'i', 'P', 'q', 'R', 't'])
const dockerServiceOptionsWithValue = new Set([
  '--constraint',
  '--container-label',
  '--credential-spec',
  '--endpoint-mode',
  '--generic-resource',
  '--group',
  '--limit-cpu',
  '--limit-memory',
  '--mode',
  '--placement-pref',
  '--replicas',
  '--reserve-cpu',
  '--reserve-memory',
  '--restart-condition',
  '--restart-delay',
  '--restart-max-attempts',
  '--restart-window',
  '--rollback-delay',
  '--rollback-failure-action',
  '--rollback-max-failure-ratio',
  '--rollback-monitor',
  '--rollback-order',
  '--update-delay',
  '--update-failure-action',
  '--update-max-failure-ratio',
  '--update-monitor',
  '--update-order',
  '--update-parallelism',
  '--secret',
  '--config',
])
const dockerServiceOptionsWithoutValue = new Set([
  '--detach',
  '--help',
  '--no-resolve-image',
  '--quiet',
  '--with-registry-auth',
])
const dockerRootOptionsWithoutValue = new Set([
  '--debug',
  '--help',
  '--tls',
  '--tlsverify',
  '--version',
  '-D',
])

function shellTokens(source) {
  return [
    ...source.matchAll(/(?:\$'(?:\\.|[^'\\])*'|"(?:\\.|[^"\\])*"|'[^']*'|\\.|[^\s\\])+/g),
  ].map(match => ({
    value: match[0],
    start: match.index,
    end: match.index + match[0].length,
  }))
}

function decodeAnsiCQuotedWord(token, sourcePosition = index => index) {
  const content = token.slice(2, -1)
  let value = ''
  const positions = [sourcePosition(2)]
  const simpleEscapes = {
    'a': '\x07',
    'b': '\b',
    'e': '\x1b',
    'E': '\x1b',
    'f': '\f',
    'n': '\n',
    'r': '\r',
    't': '\t',
    'v': '\v',
    '\\': '\\',
    "'": "'",
    '"': '"',
    '?': '?',
  }

  for (let index = 0; index < content.length;) {
    let decoded = content[index]
    let consumed = 1
    if (content[index] === '\\' && index + 1 < content.length) {
      const escape = content[index + 1]
      const numericEscape = content.slice(index + 2).match(/^[0-9a-f]{1,2}/i)
      const octalEscape = content.slice(index + 1).match(/^[0-7]{1,3}/)
      const unicodeEscape = content.slice(index + 2).match(/^(u[0-9a-f]{4}|U[0-9a-f]{8})/i)

      if (escape === 'x' && numericEscape) {
        decoded = String.fromCharCode(Number.parseInt(numericEscape[0], 16))
        consumed = numericEscape[0].length + 2
      } else if (unicodeEscape) {
        const digits = unicodeEscape[0].slice(1)
        const codePoint = Number.parseInt(digits, 16)
        decoded =
          digits.length === 4 || codePoint <= 0x10ffff
            ? String.fromCodePoint(codePoint)
            : unicodeEscape[0]
        consumed = unicodeEscape[0].length + 1
      } else if (octalEscape) {
        decoded = String.fromCharCode(Number.parseInt(octalEscape[0], 8))
        consumed = octalEscape[0].length + 1
      } else if (escape === 'c' && index + 2 < content.length) {
        const control = content[index + 2]
        decoded = String.fromCharCode(
          control === '?' ? 0x7f : control.toUpperCase().charCodeAt(0) & 0x1f,
        )
        consumed = 3
      } else {
        decoded = simpleEscapes[escape] ?? escape
        consumed = 2
      }
    }

    value += decoded
    const endPosition = sourcePosition(index + consumed + 2)
    for (let count = 0; count < decoded.length; count += 1) positions.push(endPosition)
    index += consumed
  }

  return { value, positions }
}

function splitShellControlOperators(token) {
  const fragments = []
  let fragmentStart = 0
  let quote

  for (let index = 0; index < token.value.length; index += 1) {
    const character = token.value[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote) {
      if (character === quote) quote = undefined
      continue
    }
    if (character === "'" || character === '"') {
      quote = character
      continue
    }
    if (character !== ';' && character !== '&' && character !== '|') continue

    if (index > fragmentStart) {
      fragments.push({
        value: token.value.slice(fragmentStart, index),
        start: token.start + fragmentStart,
        end: token.start + index,
      })
    }
    const operatorEnd = index + (token.value[index + 1] === character ? 2 : 1)
    fragments.push({
      value: token.value.slice(index, operatorEnd),
      start: token.start + index,
      end: token.start + operatorEnd,
    })
    fragmentStart = operatorEnd
    index = operatorEnd - 1
  }

  if (fragmentStart < token.value.length) {
    fragments.push({
      value: token.value.slice(fragmentStart),
      start: token.start + fragmentStart,
      end: token.end,
    })
  }

  return fragments
}

function isShellControlOperator(value) {
  return [';', '&', '&&', '|', '||'].includes(value)
}

function shellWords(source) {
  const words = []
  for (const token of shellTokens(source).flatMap(splitShellControlOperators)) {
    const previous = words.at(-1)
    if (
      previous?.end === token.start &&
      !isShellControlOperator(previous.value) &&
      !isShellControlOperator(token.value)
    ) {
      previous.value += token.value
      previous.end = token.end
    } else {
      words.push({ ...token })
    }
  }
  return words
}

function shellAssignmentEvents(source) {
  const events = []
  const pendingAssignments = []
  const nestedRanges = shellNestedExecutionRanges(source)
  let commandName
  let previousEnd = 0
  let persistsAssignments = false

  const finishCommand = position => {
    if (commandName === undefined || persistsAssignments) {
      for (const assignment of pendingAssignments) events.push({ ...assignment, position })
    }
    pendingAssignments.length = 0
    commandName = undefined
    persistsAssignments = false
  }

  for (const word of shellWords(source)) {
    if (nestedRanges.some(range => word.start >= range.start && word.start < range.end)) {
      previousEnd = word.end
      continue
    }

    let lineBreak = -1
    for (let index = previousEnd; index < word.start; index += 1) {
      if (source[index] === '\n' || source[index] === '\r') {
        if (!isShellEscaped(source, index)) {
          lineBreak = index
          break
        }
        if (source[index] === '\r' && source[index + 1] === '\n') index += 1
      }
    }
    if (lineBreak !== -1) finishCommand(lineBreak)

    if (word.value === '(' || word.value === ')' || isShellControlOperator(word.value)) {
      finishCommand(word.end)
      previousEnd = word.end
      continue
    }

    const decoded = decodeShellWord(word.value).value
    const assignment = decoded.match(/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/)
    if (assignment && (commandName === undefined || persistsAssignments)) {
      pendingAssignments.push({ name: assignment[1], value: assignment[2] })
    } else if (commandName === undefined) {
      commandName = commandWord(decoded)
      persistsAssignments = shellAssignmentBuiltins.has(commandName)
    }
    previousEnd = word.end
  }

  finishCommand(source.length)
  return events
}

function shellCommentStart(source, index) {
  return source[index] === '#' && (index === 0 || /[\s;&|()<>]/.test(source[index - 1]))
}

function shellCommentEnd(source, start) {
  return source.indexOf('\n', start)
}

function shellCommandWordStarts(source, initiallyInsideDoubleBracketTest = false) {
  const commandKeywords = new Set(['!', 'do', 'elif', 'else', 'if', 'then', 'until', 'while'])
  const commandWrappers = new Set(['builtin', 'command', 'env', 'exec', 'sudo'])
  const sudoOptionsWithValue = new Set(['u', 'g', 'h', 'p', 'C', 'D', 'R', 'T', 'U', 'r', 't'])
  const starts = new Set()
  let expectingCommand = true
  let insideDoubleBracketTest = initiallyInsideDoubleBracketTest
  let commandWrapper
  let skipWrapperArgument = false
  let wrapperOptionsEnded = false
  let previousEnd = 0

  for (const word of shellWords(source)) {
    for (let index = previousEnd; index < word.start; index += 1) {
      if (source[index] === '\n' || source[index] === '\r') {
        if (!isShellEscaped(source, index)) {
          expectingCommand = true
          commandWrapper = undefined
          skipWrapperArgument = false
          wrapperOptionsEnded = false
          break
        }
        if (source[index] === '\r' && source[index + 1] === '\n') index += 1
      }
    }

    const value = decodeShellWord(word.value).value
    if (insideDoubleBracketTest) {
      if (word.value === ']]') {
        insideDoubleBracketTest = false
        expectingCommand = false
      }
      previousEnd = word.end
      continue
    }

    if (isShellControlOperator(word.value)) {
      expectingCommand = true
      commandWrapper = undefined
      skipWrapperArgument = false
      wrapperOptionsEnded = false
      previousEnd = word.end
      continue
    }

    if (expectingCommand) {
      if (skipWrapperArgument) {
        skipWrapperArgument = false
        previousEnd = word.end
        continue
      }

      if (value === '[[') {
        insideDoubleBracketTest = true
        expectingCommand = false
        commandWrapper = undefined
        skipWrapperArgument = false
        wrapperOptionsEnded = false
        previousEnd = word.end
        continue
      }
      if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(value) || commandKeywords.has(commandWord(value))) {
        previousEnd = word.end
        continue
      }

      if (commandWrapper && !wrapperOptionsEnded) {
        const option = rawCommandToken(word.value)
        if (commandWrapper === 'exec') {
          if (option === '-a') {
            skipWrapperArgument = true
            previousEnd = word.end
            continue
          }
          if (/^-[cl]+$/.test(option)) {
            previousEnd = word.end
            continue
          }
          if (option === '--') {
            wrapperOptionsEnded = true
            previousEnd = word.end
            continue
          }
        } else if (commandWrapper === 'builtin') {
          if (option === '-p') {
            previousEnd = word.end
            continue
          }
          if (option === '--') {
            wrapperOptionsEnded = true
            previousEnd = word.end
            continue
          }
        } else if (commandWrapper === 'command') {
          if (option === '-p') {
            previousEnd = word.end
            continue
          }
          if (option === '-v' || option === '-V') {
            commandWrapper = undefined
            expectingCommand = false
            previousEnd = word.end
            continue
          }
          if (option === '--') {
            wrapperOptionsEnded = true
            previousEnd = word.end
            continue
          }
        } else if (commandWrapper === 'env') {
          if (option === '--') {
            wrapperOptionsEnded = true
            previousEnd = word.end
            continue
          }
          if (['-i', '--ignore-environment', '-0', '--null', '-v', '--debug'].includes(option)) {
            previousEnd = word.end
            continue
          }
          if (
            ['-u', '--unset', '-C', '--chdir', '-S', '--split-string', '--argv0'].includes(option)
          ) {
            skipWrapperArgument = true
            previousEnd = word.end
            continue
          }
          if (
            /^--(?:unset|chdir|split-string|argv0)=/.test(option) ||
            /^-(?:u|C|S).+/.test(option)
          ) {
            previousEnd = word.end
            continue
          }
          if (option.startsWith('-')) {
            previousEnd = word.end
            continue
          }
        } else if (commandWrapper === 'sudo') {
          if (option === '--') {
            wrapperOptionsEnded = true
            previousEnd = word.end
            continue
          }
          if (
            [
              '-u',
              '--user',
              '-g',
              '--group',
              '-h',
              '--host',
              '-p',
              '--prompt',
              '-C',
              '--close-from',
              '-D',
              '--chdir',
              '-R',
              '--chroot',
              '-T',
              '--command-timeout',
              '-U',
              '--other-user',
              '-r',
              '--role',
              '-t',
              '--type',
            ].includes(option)
          ) {
            skipWrapperArgument = true
            previousEnd = word.end
            continue
          }
          if (
            /^--(?:user|group|host|prompt|close-from|chdir|chroot|command-timeout|other-user|role|type)=/.test(
              option,
            ) ||
            /^-(?:u|g|h|p|C|D|R|T|U|r|t).+/.test(option)
          ) {
            previousEnd = word.end
            continue
          }
          if (/^-[^-]{2,}$/.test(option)) {
            const clusteredOptions = option.slice(1)
            for (let index = 0; index < clusteredOptions.length; index += 1) {
              if (!sudoOptionsWithValue.has(clusteredOptions[index])) continue
              skipWrapperArgument = index === clusteredOptions.length - 1
              break
            }
            previousEnd = word.end
            continue
          }
          if (option.startsWith('-')) {
            previousEnd = word.end
            continue
          }
        }
      }

      starts.add(word.start)
      const command = commandWord(value).split('/').at(-1)
      commandWrapper = commandWrappers.has(command) ? command : undefined
      skipWrapperArgument = false
      wrapperOptionsEnded = false
      expectingCommand = commandWrapper !== undefined
    }

    previousEnd = word.end
  }

  return starts
}

function shellCommandScriptArgumentStarts(source) {
  const shellInterpreters = new Set(['bash', 'dash', 'ksh', 'sh', 'zsh'])
  const words = shellWords(source)
  const commandWordStartPositions = shellCommandWordStarts(source)
  const starts = new Map()

  for (let index = 0; index < words.length; index += 1) {
    if (!commandWordStartPositions.has(words[index].start)) continue

    const executable = commandWord(decodeShellWord(words[index].value).value).split('/').at(-1)
    if (executable === 'eval') {
      for (let argument = index + 1; argument < words.length; argument += 1) {
        if (isShellControlOperator(words[argument].value)) break
        starts.set(words[argument].start, 0)
      }
      continue
    }
    if (executable === 'env') {
      for (let argument = index + 1; argument < words.length; argument += 1) {
        const option = rawCommandToken(words[argument].value)
        const decodedOption = decodeShellWord(words[argument].value).value
        if (isShellControlOperator(option) || option === '--') break
        if (option === '-S' || option === '--split-string') {
          const script = words[argument + 1]
          if (script && !isShellControlOperator(script.value)) starts.set(script.start, 0)
          break
        }
        if (decodedOption.startsWith('--split-string=')) {
          starts.set(words[argument].start, '--split-string='.length)
          break
        }
        if (decodedOption.startsWith('-S') && decodedOption.length > 2) {
          starts.set(words[argument].start, 2)
          break
        }
        if (
          ['-u', '--unset', '-C', '--chdir', '--argv0'].includes(option) ||
          /^--(?:unset|chdir|argv0)=/.test(option) ||
          /^-(?:u|C).+/.test(option)
        ) {
          if (['-u', '--unset', '-C', '--chdir', '--argv0'].includes(option)) argument += 1
          continue
        }
        if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(decodedOption) || option.startsWith('-')) continue
        break
      }
      continue
    }
    if (!shellInterpreters.has(executable)) continue

    for (let argument = index + 1; argument < words.length; argument += 1) {
      const option = rawCommandToken(words[argument].value)
      if (isShellControlOperator(option) || option === '--') break
      if (
        option === '-o' ||
        option === '+o' ||
        option === '-O' ||
        option === '+O' ||
        option === '--rcfile' ||
        option === '--init-file'
      ) {
        const value = words[argument + 1]
        if (!value || isShellControlOperator(value.value)) break
        argument += 1
        continue
      }
      const decodedOption = decodeShellWord(words[argument].value).value
      const shortCommandOption = decodedOption.match(/^-[a-z]*?c/i)
      if (option === '--command' || shortCommandOption) {
        const attachedScriptOffset = shortCommandOption?.[0].length
        if (attachedScriptOffset !== undefined && decodedOption.length > attachedScriptOffset) {
          starts.set(words[argument].start, attachedScriptOffset)
        } else {
          const script = words[argument + 1]
          if (script && !isShellControlOperator(script.value)) starts.set(script.start, 0)
        }
        break
      }
      if (!option.startsWith('-')) break
    }
  }

  return starts
}

function commandSubstitutionEnd(source, start) {
  let depth = 1
  let quote

  for (let index = start + 2; index < source.length; index += 1) {
    const character = source[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote) {
      if (character === quote) quote = undefined
      continue
    }
    if (character === "'" || character === '"') {
      quote = character
    } else if (shellCommentStart(source, index)) {
      const end = shellCommentEnd(source, index)
      if (end === -1) return -1
      index = end
    } else if (character === '`') {
      const end = source.indexOf('`', index + 1)
      if (end === -1) return -1
      index = end
    } else if (character === '(') {
      depth += 1
    } else if (character === ')' && --depth === 0) {
      return index
    }
  }

  return -1
}

function backtickSubstitutionEnd(source, start) {
  for (let index = start + 1; index < source.length; index += 1) {
    if (source[index] === '\\') {
      index += 1
    } else if (source[index] === '`') {
      return index
    }
  }
  return -1
}

function shellSubstitutionRanges(source) {
  const ranges = []
  let quote

  for (let index = 0; index < source.length; index += 1) {
    const character = source[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote === "'") {
      if (character === "'") quote = undefined
      continue
    }
    if (quote === '"' && character === '"') {
      quote = undefined
      continue
    }

    if (source.startsWith('$(', index)) {
      const end = commandSubstitutionEnd(source, index)
      if (end !== -1) {
        ranges.push({ start: index + 2, end })
        index = end
      }
    } else if (!quote && (source.startsWith('<(', index) || source.startsWith('>(', index))) {
      const end = commandSubstitutionEnd(source, index)
      if (end !== -1) {
        ranges.push({ start: index + 2, end })
        index = end
      }
    } else if (character === '`') {
      const end = backtickSubstitutionEnd(source, index)
      if (end !== -1) {
        ranges.push({ start: index + 1, end })
        index = end
      }
    } else if (!quote && (character === "'" || character === '"')) {
      quote = character
    }
  }

  return ranges
}

function parenthesizedCommandEnd(source, start) {
  let depth = 1
  let quote

  for (let index = start + 1; index < source.length; index += 1) {
    const character = source[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote) {
      if (character === quote) quote = undefined
      continue
    }
    if (character === "'" || character === '"') {
      quote = character
    } else if (shellCommentStart(source, index)) {
      const end = shellCommentEnd(source, index)
      if (end === -1) break
      index = end
    } else if (character === '`') {
      const end = backtickSubstitutionEnd(source, index)
      if (end === -1) return -1
      index = end
    } else if (
      source.startsWith('$(', index) ||
      source.startsWith('<(', index) ||
      source.startsWith('>(', index)
    ) {
      const end = commandSubstitutionEnd(source, index)
      if (end === -1) return -1
      index = end
    } else if (character === '(') {
      depth += 1
    } else if (character === ')' && --depth === 0) {
      return index
    }
  }

  return -1
}

function shellParenthesizedRanges(source) {
  const ranges = []
  let quote

  for (let index = 0; index < source.length; index += 1) {
    const character = source[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote) {
      if (character === quote) quote = undefined
      continue
    }
    if (character === "'" || character === '"') {
      quote = character
    } else if (shellCommentStart(source, index)) {
      const end = shellCommentEnd(source, index)
      if (end === -1) break
      index = end
    } else if (character === '`') {
      const end = backtickSubstitutionEnd(source, index)
      if (end !== -1) index = end
    } else if (
      source.startsWith('$(', index) ||
      source.startsWith('<(', index) ||
      source.startsWith('>(', index)
    ) {
      const end = commandSubstitutionEnd(source, index)
      if (end !== -1) index = end
    } else if (character === '(' && source[index + 1] !== '(' && source[index - 1] !== '(') {
      const end = parenthesizedCommandEnd(source, index)
      if (end !== -1) {
        ranges.push({ start: index + 1, end })
        index = end
      }
    }
  }

  return ranges
}

function shellNestedExecutionRanges(source) {
  const ranges = [...shellSubstitutionRanges(source), ...shellParenthesizedRanges(source)]
  return ranges.filter(
    range =>
      !ranges.some(
        parent =>
          parent !== range &&
          parent.start <= range.start &&
          parent.end >= range.end &&
          (parent.start < range.start || parent.end > range.end),
      ),
  )
}

function shellAssignmentEventsDeep(source, offset = 0) {
  const events = shellAssignmentEvents(source).map(event => ({
    ...event,
    position: event.position + offset,
    scopeStart: offset,
    scopeEnd: offset + source.length,
  }))

  for (const range of shellNestedExecutionRanges(source)) {
    events.push(
      ...shellAssignmentEventsDeep(source.slice(range.start, range.end), offset + range.start),
    )
  }

  return events.sort((left, right) => left.position - right.position)
}

function shellCommandWords(source, offset = 0, sourcePositions, checkUnresolvedCommands = true) {
  const words = []
  const quotedRanges = []
  const executedScriptArguments = shellCommandScriptArgumentStarts(source)
  const sourcePosition = index => sourcePositions?.[index] ?? offset + index
  const context = { source, checkUnresolvedCommands }

  for (const word of shellWords(source)) {
    const decoded = decodeShellWord(word.value, index => sourcePosition(word.start + index))
    const executedScriptOffset = executedScriptArguments.get(word.start)
    const isExecutedScript = executedScriptOffset !== undefined
    const assignment = decoded.value.match(/^[A-Za-z_][A-Za-z0-9_]*=/)
    const nestedValue = assignment ? decoded.value.slice(assignment[0].length) : decoded.value
    const nestedPositions = assignment
      ? decoded.positions.slice(assignment[0].length)
      : decoded.positions
    const recursiveValue = isExecutedScript ? nestedValue.slice(executedScriptOffset) : nestedValue
    const recursivePositions = isExecutedScript
      ? nestedPositions.slice(executedScriptOffset)
      : nestedPositions
    if (/\s/.test(nestedValue) || isExecutedScript) {
      quotedRanges.push({ start: word.start, end: word.end })
      words.push({
        ...word,
        value: decoded.value,
        start: sourcePosition(word.start),
        end: sourcePosition(word.end),
        context,
        contextStart: word.start,
        contextEnd: word.end,
      })
      words.push(
        ...shellCommandWords(
          recursiveValue,
          0,
          recursivePositions,
          isExecutedScript ? checkUnresolvedCommands : false,
        ),
      )
    } else {
      words.push({
        ...word,
        value: decoded.value,
        start: sourcePosition(word.start),
        end: sourcePosition(word.end),
        context,
        contextStart: word.start,
        contextEnd: word.end,
      })
    }
  }

  for (const range of shellSubstitutionRanges(source)) {
    if (quotedRanges.some(quoted => range.start >= quoted.start && range.start < quoted.end)) {
      continue
    }
    const contentPositions = Array.from({ length: range.end - range.start + 1 }, (_, index) =>
      sourcePosition(range.start + index),
    )
    words.push(
      ...shellCommandWords(
        source.slice(range.start, range.end),
        0,
        contentPositions,
        checkUnresolvedCommands,
      ),
    )
  }

  return words
}

function decodeShellWord(word, sourcePosition = index => index) {
  let value = ''
  const positions = [sourcePosition(0)]
  const append = (decoded, endPositions) => {
    value += decoded
    for (const position of endPositions) positions.push(position)
  }

  for (let index = 0; index < word.length;) {
    if (word.startsWith("$'", index)) {
      const quoted = word.slice(index).match(/^\$'(?:\\.|[^'\\])*'/)?.[0]
      if (quoted) {
        const decoded = decodeAnsiCQuotedWord(quoted, position => sourcePosition(index + position))
        append(decoded.value, decoded.positions.slice(1))
        index += quoted.length
        continue
      }
    }

    const character = word[index]
    if (character === "'" || character === '"') {
      const quote = character
      index += 1
      while (index < word.length && word[index] !== quote) {
        if (word[index] === '\\' && index + 1 < word.length) {
          append(word[index + 1], [sourcePosition(index + 2)])
          index += 2
        } else {
          append(word[index], [sourcePosition(index + 1)])
          index += 1
        }
      }
      if (word[index] === quote) index += 1
      if (positions.length === 1) positions[0] = sourcePosition(index)
      continue
    }

    if (character === '\\' && index + 1 < word.length) {
      append(word[index + 1], [sourcePosition(index + 2)])
      index += 2
      continue
    }

    append(character, [sourcePosition(index + 1)])
    index += 1
  }

  if (positions.length === 1) positions[0] = sourcePosition(word.length)
  return { value, positions }
}

function unquoteShellToken(token) {
  if (token.startsWith("$'") && token.endsWith("'")) {
    return decodeAnsiCQuotedWord(token).value
  }
  return (token.startsWith('"') && token.endsWith('"')) ||
    (token.startsWith("'") && token.endsWith("'"))
    ? token.slice(1, -1)
    : token
}

function rawCommandToken(token) {
  return token
    .replace(/['"]/g, '')
    .replace(/\\(.)/g, '$1')
    .replace(/^[($`]+|[);`]+$/g, '')
}

function commandWord(token) {
  return rawCommandToken(token).toLowerCase()
}

function isDockerCommandScript(value) {
  const firstWord = shellWords(value)[0]
  if (!firstWord || /^[\s]*[$`]/.test(value)) return false

  return ['docker', 'docker-compose'].includes(commandWord(decodeShellWord(firstWord.value).value))
}

function hasStaticNonDockerExecutableName(value) {
  if (/\s/.test(value.trim())) return false
  const basename = value.trim().split(/[\\/]/).at(-1)
  return (
    /^[A-Za-z0-9_.+-]+$/.test(basename) &&
    !['docker', 'docker-compose'].includes(commandWord(basename))
  )
}

function managementSubcommandIndex(tokens, groupIndex) {
  for (let index = groupIndex + 1; index < tokens.length; index += 1) {
    const option = rawCommandToken(tokens[index].value)
    if (dockerManagementGroupOptionsWithValue.has(option)) {
      index += 1
      continue
    }
    if (!option.startsWith('-')) return index
  }
  return -1
}

// Docker resources whose subcommand follows the group word: `docker container run`.
const dockerManagementGroups = new Set([
  'builder',
  'container',
  'image',
  'network',
  'system',
  'volume',
])
const dockerManagementGroupAliases = new Map([['buildx', 'builder']])
const dockerContainerSubcommandAliases = new Map([
  ['list', 'ls'],
  ['remove', 'rm'],
])

const dockerRootSubcommands = new Set([
  ...composeSubcommands,
  ...dockerManagementGroups,
  'buildx',
  'checkpoint',
  'commit',
  'context',
  'export',
  'history',
  'import',
  'info',
  'inspect',
  'login',
  'logout',
  'manifest',
  'plugin',
  'rename',
  'rmi',
  'save',
  'search',
  'secret',
  'service',
  'stack',
  'stats',
  'swarm',
  'tag',
  'trust',
  'update',
])

function shellCommandTail(source, start) {
  const command = source.slice(start)
  const tokens = shellWords(command)
  let previousEnd = 0
  for (const token of tokens) {
    for (let position = previousEnd; position < token.start; position += 1) {
      if (
        (command[position] === '\n' || command[position] === '\r') &&
        !isShellEscaped(command, position)
      ) {
        return command.slice(0, position)
      }
    }
    if (isShellControlOperator(token.value) || token.value === '(' || token.value === ')') {
      return command.slice(0, token.start)
    }
    previousEnd = token.end
  }
  return command
}

function hasDockerSubcommandAfter(source, start, matrixContext) {
  const command = source.slice(start)
  const tokens = shellWords(command)
  const substitutions = shellSubstitutionRanges(source)
  let previousEnd = 0
  const hasUnsafePublishAfter = (index, startPosition) => {
    let optionStart = startPosition
    for (; index < tokens.length; index += 1) {
      const optionToken = tokens[index]
      for (let position = optionStart; position < optionToken.start; position += 1) {
        if (
          (command[position] === '\n' || command[position] === '\r') &&
          !isShellEscaped(command, position)
        ) {
          return false
        }
      }
      if (isShellControlOperator(optionToken.value)) return false
      const publishValues = dockerPublishValues(
        `${optionToken.value} ${tokens[index + 1]?.value ?? ''}`,
        undefined,
        false,
        false,
      )
      if (publishValues.some(value => !isSafeDockerPublishValue(value))) return true
      optionStart = optionToken.end
    }
    return false
  }

  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index]
    for (let position = previousEnd; position < token.start; position += 1) {
      if (
        (command[position] === '\n' || command[position] === '\r') &&
        !isShellEscaped(command, position)
      ) {
        return false
      }
    }
    const sourceStart = start + token.start
    if (substitutions.some(range => sourceStart >= range.start && sourceStart < range.end)) {
      previousEnd = token.end
      continue
    }
    if (isShellControlOperator(token.value)) return false
    const option = rawCommandToken(token.value)
    if (dockerRootOptionsWithValue.has(option)) {
      index += 1
      previousEnd = tokens[index]?.end ?? token.end
      continue
    }
    if (option.startsWith('-')) {
      previousEnd = token.end
      continue
    }
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(decodeShellWord(token.value).value)) {
      previousEnd = token.end
      continue
    }
    const decoded = decodeShellWord(token.value).value
    if (
      /^\$(?:\{[^}]+\}|[A-Za-z_][A-Za-z0-9_]*|\d|[!#$?*@-])$/.test(decoded) ||
      /^\$\([\s\S]*\)$/.test(decoded) ||
      /^`[\s\S]*`$/.test(decoded)
    ) {
      previousEnd = token.end
      continue
    }
    const subcommand = commandWord(decoded)
    if (subcommand === 'run' || subcommand === 'create') {
      return hasUnsafePublishAfter(index + 1, token.end)
    }
    if (subcommand === 'compose') return true
    if (!dockerRootSubcommands.has(subcommand)) return false
    if (subcommand === 'rm') return true
    if (
      ![
        'builder',
        'buildx',
        'container',
        'image',
        'network',
        'service',
        'system',
        'volume',
      ].includes(subcommand)
    ) {
      return false
    }
    for (let childIndex = index + 1; childIndex < tokens.length; childIndex += 1) {
      const child = tokens[childIndex]
      for (let position = token.end; position < child.start; position += 1) {
        if (
          (command[position] === '\n' || command[position] === '\r') &&
          !isShellEscaped(command, position)
        ) {
          return false
        }
      }
      if (isShellControlOperator(child.value)) return false
      const childOption = rawCommandToken(child.value)
      if (dockerManagementGroupOptionsWithValue.has(childOption)) {
        childIndex += 1
        continue
      }
      if (
        childOption.startsWith('-') ||
        /^[A-Za-z_][A-Za-z0-9_]*=/.test(decodeShellWord(child.value).value)
      ) {
        continue
      }
      const childCommand = commandWord(decodeShellWord(child.value).value)
      if (subcommand === 'container') {
        if (childCommand === 'run' || childCommand === 'create') {
          return hasUnsafePublishAfter(childIndex + 1, child.end)
        }
        if (childCommand === 'prune') {
          return !hasJobLabelFilter(shellCommandTail(command, child.end), matrixContext)
        }
        return ['list', 'ls', 'rm', 'remove'].includes(childCommand)
      }
      if (subcommand === 'service') {
        return childCommand === 'create' && hasUnsafePublishAfter(childIndex + 1, child.end)
      }
      if (childCommand === 'prune') {
        return (
          subcommand === 'system' ||
          !hasJobLabelFilter(shellCommandTail(command, child.end), matrixContext)
        )
      }
      return false
    }
    return false
  }
  return false
}

function dockerInvocations(source, { checkUnresolvedCommands = true, matrixContext } = {}) {
  const wordsByContext = new Map()
  for (const token of shellCommandWords(source, 0, undefined, checkUnresolvedCommands)) {
    const words = wordsByContext.get(token.context) ?? []
    words.push(token)
    wordsByContext.set(token.context, words)
  }

  const invocations = []

  for (const [context, words] of wordsByContext) {
    words.sort((left, right) => left.contextStart - right.contextStart)
    const assignmentEvents = shellAssignmentEventsDeep(context.source)
    const commandWordStarts = shellCommandWordStarts(context.source)
    const matches = []

    for (const word of words) {
      const assignments = new Map()
      const unresolvedAssignments = new Set()
      for (const { name, value, position, scopeStart, scopeEnd } of assignmentEvents) {
        if (position > word.contextStart) break
        if (
          !(scopeStart === 0 && scopeEnd === context.source.length) &&
          !(word.contextStart >= scopeStart && word.contextStart < scopeEnd)
        ) {
          continue
        }
        if (/[$`]/.test(value)) {
          if (isDockerCommandScript(value) || hasStaticNonDockerExecutableName(value)) {
            assignments.set(name, value)
            unresolvedAssignments.delete(name)
          } else {
            assignments.delete(name)
            unresolvedAssignments.add(name)
          }
        } else {
          assignments.set(name, value)
          unresolvedAssignments.delete(name)
        }
      }

      const variable = word.value.match(
        /^\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))$/,
      )
      const variableName = variable?.[1] ?? variable?.[2]
      const commandPosition = commandWordStarts.has(word.contextStart)
      const resolvesVariable = variableName && assignments.has(variableName)
      if (
        context.checkUnresolvedCommands &&
        /[$`]/.test(word.value) &&
        !resolvesVariable &&
        ((commandPosition && variableName && unresolvedAssignments.has(variableName)) ||
          hasDockerSubcommandAfter(context.source, word.contextEnd, matrixContext))
      ) {
        const substitutionRunsDocker = shellSubstitutionRanges(context.source).some(
          range =>
            range.start >= word.contextStart &&
            range.start < word.contextEnd &&
            dockerInvocations(context.source.slice(range.start, range.end), {
              checkUnresolvedCommands: false,
              matrixContext,
            }).length > 0,
        )
        if (!substitutionRunsDocker) {
          throw new Error(
            `Cannot statically resolve shell command ${variableName ? `variable ${variableName}` : word.value}`,
          )
        }
      }
      const value = variable
        ? (assignments.get(variable[1] ?? variable[2]) ?? word.value)
        : word.value
      const command = commandWord(value)
      if (
        ['docker', 'docker-compose'].some(
          executable => command === executable || command.endsWith(`/${executable}`),
        )
      ) {
        matches.push({ ...word, command, assignments })
      }
    }

    for (let matchIndex = 0; matchIndex < matches.length; matchIndex += 1) {
      const match = matches[matchIndex]
      const end = matches[matchIndex + 1]?.contextStart ?? context.source.length
      const afterDocker = match.contextEnd

      if (match.command.endsWith('/docker-compose') || match.command === 'docker-compose') {
        invocations.push({
          start: match.start,
          subcommand: 'compose',
          arguments: context.source.slice(afterDocker, end),
          command: context.source.slice(match.contextStart, end),
          assignments: match.assignments,
        })
        continue
      }

      const tokens = shellWords(context.source.slice(afterDocker, end))

      for (let index = 0; index < tokens.length; index += 1) {
        const token = commandWord(tokens[index].value)

        if (token === '-compose') {
          invocations.push({
            start: match.start,
            subcommand: 'compose',
            arguments: context.source.slice(afterDocker + tokens[index].end, end),
            command: context.source.slice(match.contextStart, end),
            assignments: match.assignments,
          })
          break
        }

        // Root options are case-sensitive (`-H` is not `-h`), so match them on the raw token.
        const option = rawCommandToken(tokens[index].value)

        if (dockerRootOptionsWithValue.has(option)) {
          if (!tokens[index + 1]) break
          index += 1
          continue
        }

        const attachedValueOption = [...dockerRootOptionsWithValue].some(
          rootOption =>
            option.startsWith(`${rootOption}=`) ||
            (rootOption.length === 2 &&
              rootOption.startsWith('-') &&
              option.startsWith(rootOption) &&
              option.length > 2),
        )
        if (
          attachedValueOption ||
          dockerRootOptionsWithoutValue.has(option) ||
          option.startsWith('-')
        ) {
          continue
        }

        let subcommandIndex = index
        let group
        const managementGroup = dockerManagementGroupAliases.get(token) ?? token
        if (dockerManagementGroups.has(managementGroup)) {
          subcommandIndex = managementSubcommandIndex(tokens, index)
          if (subcommandIndex === -1) break
          group = managementGroup
        }

        const parsedSubcommand = commandWord(tokens[subcommandIndex].value)
        const subcommand =
          group === 'container'
            ? (dockerContainerSubcommandAliases.get(parsedSubcommand) ?? parsedSubcommand)
            : parsedSubcommand
        invocations.push({
          start: match.start,
          group,
          subcommand,
          arguments: context.source.slice(afterDocker + tokens[subcommandIndex].end, end),
          command: context.source.slice(match.contextStart, end),
          assignments: match.assignments,
        })
        break
      }
    }
  }

  return invocations.sort((left, right) => left.start - right.start)
}

// Container commands: top-level (`docker rm`) or under the `container` group (`docker container rm`).
function isContainerCommand(invocation, subcommands) {
  return (
    subcommands.includes(invocation.subcommand) &&
    (invocation.group === undefined || invocation.group === 'container')
  )
}

// Short flags are read from grouped tokens; true assignments normalize to the flag name.
function dockerFlags(args) {
  const flags = new Set()
  for (const token of shellTokens(args)) {
    const word = rawCommandToken(token.value)
    if (word.startsWith('--')) {
      const [name, value] = word.split('=', 2)
      flags.add(value !== undefined && /^(?:1|t|true)$/i.test(value) ? name : word)
    } else if (/^-[A-Za-z]=(?:1|t|true)$/i.test(word)) {
      flags.add(word[1])
    } else if (/^-[A-Za-z]+$/.test(word)) {
      for (const letter of word.slice(1)) flags.add(letter)
    }
  }
  return flags
}

function removesEveryDockerContainer(invocations) {
  const removesContainers = invocations.some(invocation => isContainerCommand(invocation, ['rm']))
  const listsEveryContainer = invocations.some(invocation => {
    if (!isContainerCommand(invocation, ['ps', 'ls'])) return false
    const flags = dockerFlags(invocation.arguments)
    const emitsIdentifiers =
      flags.has('q') ||
      flags.has('--quiet') ||
      [...flags].some(flag => flag === '--format' || flag.startsWith('--format='))
    return (flags.has('a') || flags.has('--all')) && emitsIdentifiers
  })
  return removesContainers && listsEveryContainer
}

function hasVariable(value, name) {
  const patterns = [`\\$\\{\\{\\s*(?:env\\.)?${name}\\s*\\}\\}`, `\\$\\{${name}\\}`, `\\$${name}`]
  const githubContext = {
    GITHUB_JOB: 'github.job',
    GITHUB_RUN_ATTEMPT: 'github.run_attempt',
    GITHUB_RUN_ID: 'github.run_id',
  }[name]
  if (githubContext) patterns.push(`\\$\\{\\{\\s*${githubContext}\\s*\\}\\}`)
  const variable = new RegExp(`(?:${patterns.join('|')})(?![\\w])`, 'gi')
  for (const match of value.matchAll(variable)) {
    let backslashes = 0
    for (let index = match.index - 1; index >= 0 && value[index] === '\\'; index -= 1) {
      backslashes += 1
    }
    if (backslashes % 2 === 0) return true
  }
  return false
}

function hasMatrixField(value, field) {
  const escapedField = field.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const matrixExpression = new RegExp(`\\$\\{\\{\\s*matrix\\.${escapedField}\\s*\\}\\}`, 'i')
  const envName = `MATRIX_${field.replace(/[^a-z\d_]/gi, '_').toUpperCase()}`
  return matrixExpression.test(value) || hasVariable(value, envName)
}

function hasFullMatrixExpression(value) {
  return /\$\{\{\s*toJSON\s*\(\s*matrix\s*\)\s*\}\}/i.test(value)
}

function assignedShellVariableValue(source, reference) {
  const variable = reference.match(/^\$\{?([A-Za-z_][\w]*)\}?$/)
  if (!variable) return { value: reference, expandsVariables: true, assignments: [] }

  const assignmentSource = source.split('')
  for (const { start, end } of shellNestedExecutionRanges(source)) {
    for (let index = start; index < end; index += 1) {
      if (assignmentSource[index] !== '\n' && assignmentSource[index] !== '\r') {
        assignmentSource[index] = ' '
      }
    }
  }

  const name = variable[1].replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const assignmentPattern = new RegExp(
    `^\\s*(?:export\\s+)?${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s#]+))\\s*(?:#.*)?$`,
    'gm',
  )
  const assignments = [...assignmentSource.join('').matchAll(assignmentPattern)].map(assignment => {
    if (assignment[1] !== undefined) return { value: assignment[1], expandsVariables: true }
    if (assignment[2] !== undefined) return { value: assignment[2], expandsVariables: false }
    return { value: assignment[3], expandsVariables: true }
  })
  return assignments.length > 0
    ? { ...assignments[0], assignments }
    : { value: reference, expandsVariables: true, assignments: [] }
}

function hasJobScopedContainerName(name, matrixContext) {
  const runIdentity = ['GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT', 'GITHUB_JOB'].every(variable =>
    hasVariable(name, variable),
  )
  const matrixIdentity = matrixContext
    ? !matrixContext.hasMatrix ||
      hasFullMatrixExpression(name) ||
      (!matrixContext.hasUnknownDimensions &&
        matrixContext.keys.every(key => hasMatrixField(name, key)))
    : true
  return runIdentity && matrixIdentity
}

function isSafeContainerNameWord(value) {
  const literal = value
    .replace(/\$\{\{[\s\S]*?\}\}/g, '')
    .replace(/\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*/g, '')
  return /^[A-Za-z0-9_.-]*$/.test(literal)
}

function dockerContainerName(command, source) {
  const match = /(?:^|\s)--name(?:=|\s+)(?:"([^"]*)"|'([^']*)'|([^\s]+))/i.exec(command)
  if (!match) return undefined
  const expandsVariables = match[2] === undefined
  const name = assignedShellVariableValue(source, match[1] ?? match[2] ?? match[3])
  return { ...name, expandsVariables: expandsVariables && name.expandsVariables }
}

function hasJobLabelFilter(command, matrixContext) {
  const filter = /--filter(?:=|\s+)(?:"([^"]+)"|'([^']+)'|([^\s]+))/gi

  for (const match of command.matchAll(filter)) {
    const criterion = match[1] ?? match[2] ?? match[3]
    const label = criterion.match(/^label=([\w.-]+)=(.+)$/i)
    if (!label || !/(?:task|job|run)/i.test(label[1])) continue

    const value = label[2].trim()
    if (
      ['TASK_ID', 'GITEA_TASK_ID', 'RUNNER_TASK_ID', 'CI_JOB_ID', 'GITHUB_JOB_ID'].some(name =>
        hasVariable(value, name),
      )
    ) {
      return true
    }

    const runIdentity = ['GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT', 'GITHUB_JOB'].every(name =>
      hasVariable(value, name),
    )
    const matrixIdentity = matrixContext
      ? !matrixContext.hasMatrix ||
        hasFullMatrixExpression(value) ||
        (matrixContext.keys.length > 0 &&
          !matrixContext.hasUnknownDimensions &&
          matrixContext.keys.every(key => hasMatrixField(value, key)))
      : hasFullMatrixExpression(value)
    if (runIdentity && matrixIdentity) return true
  }
  return false
}

function hasUnsafeDockerPublish(invocation, containerNameIsSafe = false) {
  const isContainerPublish = isContainerCommand(invocation, ['run', 'create'])
  const composeCommand =
    invocation.subcommand === 'compose' ? composeCommandDetails(invocation.arguments) : undefined
  const isComposeRun = composeCommand?.subcommand === 'run'
  const isServiceCreate =
    (invocation.group === 'service' && invocation.subcommand === 'create') ||
    (invocation.group === undefined &&
      invocation.subcommand === 'service' &&
      /^\s*create(?:\s|$)/.test(invocation.arguments))
  if (!isContainerPublish && !isServiceCreate && !isComposeRun) return false

  const argumentsText =
    isServiceCreate && invocation.subcommand === 'service'
      ? invocation.arguments.replace(/^\s*create\b/, '')
      : isComposeRun
        ? composeCommand.arguments
        : invocation.arguments
  return dockerPublishValues(
    argumentsText,
    invocation.assignments,
    isServiceCreate,
    true,
    containerNameIsSafe,
  ).some(value => !isSafeDockerPublishValue(value))
}

function composeCommandDetails(commandArguments) {
  const tokens = shellTokens(commandArguments)

  for (let index = 0; index < tokens.length; index += 1) {
    const token = unquoteShellToken(tokens[index].value)
    const word = commandWord(token)
    if (!token.startsWith('-') && composeSubcommands.has(word)) {
      return {
        subcommand: word,
        arguments: commandArguments.slice(tokens[index].end),
      }
    }

    const option = rawCommandToken(token)
    if (composeCommandOptionsWithValue.has(option)) {
      if (!tokens[index + 1]) return undefined
      index += 1
      continue
    }
    const attachedValueOption = [...composeCommandOptionsWithValue].some(
      valueOption =>
        option.startsWith(valueOption) &&
        option.length > valueOption.length &&
        (valueOption.startsWith('--')
          ? option[valueOption.length] === '='
          : valueOption.length === 2),
    )
    if (attachedValueOption || token.startsWith('-')) continue
  }

  return undefined
}

function isSafeDockerPublishValue(value) {
  const forbiddenCharacters = ["'", '"', '$', '`', '{', '}', '\\']
  if (forbiddenCharacters.some(character => value.includes(character))) return false

  const port = String.raw`\d+(?:-\d+)?`
  const address = String.raw`(?:(?:\d{1,3}\.){3}\d{1,3}|\[[\da-f:]+\])`
  return new RegExp(`^(?:${port}|${address}::${port})(?:/(?:tcp|udp))?$`).test(value)
}

function dockerArgumentTokens(command, assignments = new Map()) {
  const tokens = []

  for (const token of shellWords(command)) {
    const value = decodeShellWord(token.value).value
    if (!hasActiveShellExpansion(token.value)) {
      tokens.push({ value, unresolved: false })
      continue
    }

    const variable = value.match(/^\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))$/)
    const name = variable?.[1] ?? variable?.[2]
    if (name && assignments.has(name)) {
      const assignedValue = assignments.get(name)
      const quoted = token.value !== value
      if (!quoted && /[*?[]/.test(assignedValue)) {
        tokens.push({ value, unresolved: true })
        continue
      }

      const expanded = quoted ? [assignedValue] : assignedValue.trim().split(/\s+/).filter(Boolean)
      tokens.push(...expanded.map(expandedValue => ({ value: expandedValue, unresolved: false })))
      continue
    }

    tokens.push({
      value,
      unresolved: true,
      multiple: hasMultipleShellArguments(value),
      shellSplitting: hasUnquotedShellExpansion(token.value),
    })
  }

  return tokens
}

function hasMultipleShellArguments(value) {
  const shellValue = value.replace(/\$\{\{[\s\S]*?\}\}/g, '')
  const expansions = shellValue.match(/\$\{[^}]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\$[@*]|\$\(|`/g) ?? []
  const plainScalar = /^\$(?:[A-Za-z_][A-Za-z0-9_]*|\{[A-Za-z_][A-Za-z0-9_]*\})$/

  return expansions.length === 0
    ? /[$`]/.test(shellValue)
    : expansions.some(expansion => !plainScalar.test(expansion))
}

function isUnresolvedSplittingArgument(argument) {
  return argument?.multiple || (argument?.unresolved && argument.shellSplitting)
}

function hasActiveShellExpansion(value) {
  let quote

  for (let index = 0; index < value.length; index += 1) {
    const character = value[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote === "'") {
      if (character === "'") quote = undefined
      continue
    }
    if (quote === '"') {
      if (character === '"') quote = undefined
      else if (character === '$' || character === '`') return true
      continue
    }
    if (value.startsWith("$'", index)) {
      const ansiQuoted = value.slice(index).match(/^\$'(?:\\.|[^'\\])*'/)?.[0]
      if (ansiQuoted) {
        index += ansiQuoted.length - 1
        continue
      }
    }
    if (character === "'" || character === '"') quote = character
    else if (character === '$' || character === '`') return true
  }

  return false
}

function hasUnquotedShellExpansion(value) {
  let quote

  for (let index = 0; index < value.length; index += 1) {
    const character = value[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote === "'") {
      if (character === "'") quote = undefined
      continue
    }
    if (quote === '"') {
      if (character === '"') quote = undefined
      continue
    }
    if (value.startsWith("$'", index)) {
      const ansiQuoted = value.slice(index).match(/^\$'(?:\\.|[^'\\])*'/)?.[0]
      if (ansiQuoted) {
        index += ansiQuoted.length - 1
        continue
      }
    }
    if (character === "'" || character === '"') quote = character
    else if (character === '$' || character === '`') return true
  }

  return false
}

function dockerPublishValues(
  command,
  assignments,
  serviceCreate = false,
  failClosed = true,
  containerNameIsSafe = false,
) {
  const tokens = dockerArgumentTokens(command, assignments)
  const values = []
  const optionsWithValue = serviceCreate
    ? new Set([...dockerRunOptionsWithValue, ...dockerServiceOptionsWithValue])
    : dockerRunOptionsWithValue
  const optionsWithoutValue = serviceCreate
    ? new Set([...dockerRunOptionsWithoutValue, ...dockerServiceOptionsWithoutValue])
    : dockerRunOptionsWithoutValue

  for (let index = 0; index < tokens.length; index += 1) {
    const argument = tokens[index]
    const token = argument.value
    const optionName = token.split('=', 1)[0]
    if (argument.unresolved) {
      if (argument.multiple && failClosed) {
        values.push('$<unresolved-docker-argument>')
        break
      }
      if (token.startsWith('--publish=') || /^-[A-Za-z]*p(?:=|[^A-Za-z].*)/.test(token)) {
        values.push(token)
      } else if (
        token.includes('=') &&
        (optionsWithValue.has(optionName) ||
          hasShortOptionValue(token, dockerRunShortOptionsWithValue)) &&
        optionName !== '--publish' &&
        !argument.shellSplitting
      ) {
        continue
      } else if (failClosed) {
        values.push('$<unresolved-docker-argument>')
        break
      } else {
        continue
      }
      continue
    }

    if (token === '--') break
    if (token === '--publish' || token === '-p') {
      values.push(
        tokens[index + 1]?.unresolved
          ? '$<unresolved-docker-argument>'
          : (tokens[index + 1]?.value ?? '$<missing-publish-value>'),
      )
      index += 1
      continue
    }
    if (token.startsWith('--publish=')) {
      values.push(token.slice('--publish='.length))
      continue
    }

    const shortOption = token.match(/^-[A-Za-z]*p(?:=(.*)|(.*))$/)
    if (shortOption) {
      const attachedValue = shortOption[1] ?? shortOption[2]
      if (attachedValue) values.push(attachedValue)
      else {
        values.push(
          tokens[index + 1]?.unresolved
            ? '$<unresolved-docker-argument>'
            : (tokens[index + 1]?.value ?? '$<missing-publish-value>'),
        )
        index += 1
      }
      continue
    }

    if (!token.startsWith('-')) break

    if (token.includes('=')) {
      if (optionsWithValue.has(optionName) || optionsWithoutValue.has(optionName)) continue
      if (hasShortOptionValue(token, dockerRunShortOptionsWithValue)) continue
    } else if (optionsWithValue.has(token)) {
      const optionValue = tokens[index + 1]
      const safeContainerNameVariable =
        token === '--name' &&
        containerNameIsSafe &&
        optionValue?.unresolved &&
        !optionValue.multiple &&
        /^\$(?:\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*)$/.test(optionValue.value)
      if (failClosed && isUnresolvedSplittingArgument(optionValue) && !safeContainerNameVariable) {
        values.push('$<unresolved-docker-argument>')
        break
      }
      index += 1
    } else if (optionsWithoutValue.has(token)) {
      continue
    } else {
      const shortValueOption = token.match(/^-([A-Za-z])(.+)$/)
      if (shortValueOption && dockerRunShortOptionsWithValue.has(`-${shortValueOption[1]}`)) {
        continue
      }
      if (dockerRunShortOptionsWithValue.has(token)) {
        const optionValue = tokens[index + 1]
        if (failClosed && isUnresolvedSplittingArgument(optionValue)) {
          values.push('$<unresolved-docker-argument>')
          break
        }
        index += 1
      } else if (isDockerShortOptionSequence(token)) {
        continue
      } else if (failClosed) {
        values.push('$<unresolved-docker-option>')
        break
      } else {
        continue
      }
    }
  }

  return values
}

function isDockerShortOptionSequence(token) {
  if (token.startsWith('--') || !/^-[A-Za-z]+$/.test(token)) return false

  for (const letter of token.slice(1)) {
    if (dockerRunShortOptionsWithValue.has(`-${letter}`)) return true
    if (!dockerRunShortOptionsWithoutValue.has(letter)) return false
  }

  return true
}

function hasShortOptionValue(token, options) {
  const option = token.match(/^-([A-Za-z])(?:[^=]+)?=/)?.[1]
  return option !== undefined && options.has(`-${option}`)
}

function hasFixedHostPortWithVariableContainerPort(value) {
  if (
    /(?:(?:(?:\d{1,3}\.){3}\d{1,3}|localhost|\[[\da-f:]+\]):)?\d+(?:-\d+)?:\$(?:\{[^}]+\}|[A-Za-z_][\w]*|\d|[!#$?*@-])/.test(
      value,
    )
  ) {
    return true
  }

  const fixedHostPort = /(?:(?:(?:\d{1,3}\.){3}\d{1,3}|localhost|\[[\da-f:]+\]):)?\d+(?:-\d+)?:/g
  for (const match of value.matchAll(fixedHostPort)) {
    if (hasShellExpansionAt(value, match.index + match[0].length)) return true
  }
  return false
}

function hasFixedPortMapping(value) {
  const shortForm = value
    .split(/\r?\n/)
    .filter(line => !yamlMappingEntry(line))
    .join('\n')
  return (
    /(?:\d{1,3}(?:\.\d{1,3}){3}|localhost|\[[\da-f:]+\]):\d+(?:-\d+)?:\d+(?:-\d+)?|\d+(?:-\d+)?:\d+(?:-\d+)?/.test(
      shortForm,
    ) ||
    hasFixedHostPortWithVariableContainerPort(shortForm) ||
    hasVariableShortHostPort(shortForm)
  )
}

function hasVariableShortHostPort(value) {
  const variableHostPort = /(\$\{[^}]+\}|\$[A-Za-z_][\w]*|\$\d|\$[!#$?*@-]):/g
  for (const match of value.matchAll(variableHostPort)) {
    if (!isAlwaysEmptyComposeExpansion(match[1])) return true
  }
  return hasShellExpansionBeforeColon(value)
}

function hasShellExpansionBeforeColon(value) {
  for (let index = 0; index < value.length; index += 1) {
    if (!isShellExpansionStart(value, index)) continue
    const end = shellExpansionEnd(value, index)
    if (end < 0 || value[end + 1] === ':') return true
    index = end
  }
  return false
}

function hasShellExpansionAt(value, index) {
  return isShellExpansionStart(value, index)
}

function isShellExpansionStart(value, index) {
  return (
    isBraceExpansionStart(value, index) ||
    value.startsWith('$(', index) ||
    value.startsWith('<(', index) ||
    value.startsWith('>(', index) ||
    value[index] === '`'
  )
}

function isBraceExpansionStart(value, index) {
  return (
    value[index] === '{' &&
    value[index - 1] !== '$' &&
    !isShellEscaped(value, index) &&
    braceExpansionEnd(value, index) >= 0
  )
}

function isShellEscaped(value, index) {
  let backslashes = 0
  for (let cursor = index - 1; cursor >= 0 && value[cursor] === '\\'; cursor -= 1) {
    backslashes += 1
  }
  return backslashes % 2 === 1
}

function braceExpansionEnd(value, start) {
  let depth = 0
  let expandable = false
  for (let index = start; index < value.length; index += 1) {
    if (value[index] === '\\') {
      index += 1
      continue
    }
    if (value[index] === '{') {
      depth += 1
      continue
    }
    if (value[index] === '}') {
      depth -= 1
      if (depth === 0) return expandable ? index : -1
      continue
    }
    if (depth === 1 && (value[index] === ',' || value.startsWith('..', index))) {
      expandable = true
    }
  }
  return -1
}

function shellExpansionEnd(value, start) {
  if (value[start] === '`') {
    for (let index = start + 1; index < value.length; index += 1) {
      if (value[index] === '\\') {
        index += 1
      } else if (value[index] === '`') {
        return index
      }
    }
    return -1
  }
  if (value[start] === '{') return braceExpansionEnd(value, start)

  let depth = 1
  let quote = null
  for (let index = start + 2; index < value.length; index += 1) {
    const character = value[index]
    if (character === '\\' && quote !== "'") {
      index += 1
      continue
    }
    if (quote === "'") {
      if (character === "'") quote = null
      continue
    }
    if (quote === '"' && character === '"') {
      quote = null
      continue
    }
    if (quote === null && (character === "'" || character === '"')) {
      quote = character
      continue
    }
    if (quote !== "'" && isShellExpansionStart(value, index)) {
      const nestedEnd = shellExpansionEnd(value, index)
      if (nestedEnd < 0) return -1
      index = nestedEnd
      continue
    }
    if (character === '(') depth += 1
    if (character === ')') {
      depth -= 1
      if (depth === 0) return index
    }
  }
  return -1
}

function isAlwaysEmptyComposeExpansion(value) {
  return /^\$\{[A-Za-z_][\w]*(?::\+|\+)\}$/.test(value)
}

function isFixedPublishedPort(value) {
  const scalar = yamlScalar(value).trim()
  if (/^\d+(?:-\d+)?$/.test(scalar)) return true
  return /\$\{[^}]+\}|\$[A-Za-z_][\w]*/.test(scalar) && !isAlwaysEmptyComposeExpansion(scalar)
}

function hasFixedPublishedPort(value) {
  for (const line of value.split(/\r?\n/)) {
    const mapping = yamlMappingEntry(line)
    const inlineMappingValue = yamlInlineMappingValue(line, 'published')
    if (mapping?.key === 'published' && isFixedPublishedPort(mapping.value)) return true

    const inlineMapping = inlineMappingValue?.match(/^(?:"([^"]*)"|'([^']*)'|([^,}\]]+))/)
    const inlineValue = inlineMapping?.[1] ?? inlineMapping?.[2] ?? inlineMapping?.[3]
    if (inlineValue && isFixedPublishedPort(inlineValue)) return true
  }
  return false
}

function workflowMatrixContext(source) {
  const lines = source.split(/\r?\n/)
  const keys = new Set()
  let hasMatrix = false
  let hasUnknownDimensions = false

  for (let index = 0; index < lines.length; index += 1) {
    const match = lines[index].match(/^(\s*)matrix:\s*(.*?)\s*$/)
    if (!match) continue

    hasMatrix = true
    const matrixIndent = match[1].length
    if (match[2] && !match[2].startsWith('#')) {
      hasUnknownDimensions = true
      continue
    }

    for (let next = index + 1; next < lines.length; next += 1) {
      const line = lines[next]
      if (!line.trim() || line.trimStart().startsWith('#')) continue
      const indent = line.match(/^\s*/)[0].length
      if (indent <= matrixIndent) break
      if (indent !== matrixIndent + 2) continue

      const dimension = line.trim().match(/^([\w-]+):(?:\s|$)/)
      if (!dimension || dimension[1] === 'exclude') continue
      if (dimension[1] !== 'include') {
        keys.add(dimension[1])
        continue
      }

      if (line.trim().slice('include:'.length).trim()) {
        hasUnknownDimensions = true
        continue
      }

      let includeFields = 0
      for (let includeLine = next + 1; includeLine < lines.length; includeLine += 1) {
        const included = lines[includeLine]
        if (!included.trim() || included.trimStart().startsWith('#')) continue
        const includeIndent = included.match(/^\s*/)[0].length
        if (includeIndent <= indent) break

        const includedDimension = included.trim().match(/^(?:-\s*)?([\w-]+):(?:\s|$)/)
        if (includedDimension) {
          keys.add(includedDimension[1])
          includeFields += 1
        }
      }
      if (includeFields === 0) hasUnknownDimensions = true
    }
  }

  return { hasMatrix, hasUnknownDimensions, keys: [...keys] }
}

function shellScriptRegions(source, file) {
  if (!/\.ya?ml$/i.test(file)) {
    return [{ source, line: 1, checkUnresolvedCommands: file === '<input>' || /\.sh$/i.test(file) }]
  }

  const lines = source.split(/\r?\n/)
  const regions = []
  const scopedRunLines = /[\\/]workflows[\\/][^\\/]+\.ya?ml$/i.test(file)
    ? new Map(
        workflowSteps(source).flatMap(step =>
          step.runLineIndexes.map(index => [index, step.inScope]),
        ),
      )
    : undefined

  const shellForStep = runLine => {
    for (let index = runLine - 1; index >= 0; index -= 1) {
      if (/^\s*-\s+/.test(lines[index])) break
      const shell = lines[index].match(/^\s*shell:\s*([^\s#]+)/)
      if (shell) return shell[1]
    }
    return undefined
  }

  for (let index = 0; index < lines.length; index += 1) {
    const match = lines[index].match(/^(\s*)(?:-\s+)?run:\s*(.*)$/)
    if (!match) continue
    if (scopedRunLines?.has(index) && !scopedRunLines.get(index)) continue

    const line = index + 1
    const shell = shellForStep(index)
    const checkUnresolvedCommands = !['pwsh', 'powershell'].includes(shell?.toLowerCase())
    const scalar = match[2].trim()
    if (!/^[|>](?:[+-][1-9]?|[1-9][+-]?)?(?:\s+#.*)?$/.test(scalar)) {
      regions.push({ source: match[2], line, checkUnresolvedCommands })
      continue
    }

    const mappingIndent = match[1].length
    const scriptLines = []
    let contentIndent
    let next = index + 1
    for (; next < lines.length; next += 1) {
      const scriptLine = lines[next]
      if (!scriptLine.trim()) {
        scriptLines.push(scriptLine)
        continue
      }

      const indent = scriptLine.match(/^\s*/)[0].length
      if (indent <= mappingIndent || (contentIndent !== undefined && indent < contentIndent)) {
        break
      }
      contentIndent ??= indent
      scriptLines.push(scriptLine)
    }
    regions.push({ source: scriptLines.join('\n'), line: line + 1, checkUnresolvedCommands })
    index = next - 1
  }

  if (scopedRunLines) return regions
  return regions.length > 0 ? regions : [{ source, line: 1, checkUnresolvedCommands: true }]
}

export function findDockerSafetyViolations(source, file = '<input>') {
  const lines = source.split(/\r?\n/)
  const violations = []
  const isWorkflow = /[\\/]workflows[\\/][^\\/]+\.ya?ml$/.test(file)
  if (isWorkflow) assertNoYamlAnchorsOrAliases(source, file)
  const matrixContext = isWorkflow ? workflowMatrixContext(source) : undefined
  const workflowJobs = isWorkflow ? workflowJobRanges(lines) : []

  for (const script of shellScriptRegions(source, file)) {
    const invocations = dockerInvocations(script.source, {
      checkUnresolvedCommands: script.checkUnresolvedCommands,
      matrixContext,
    })

    for (const invocation of invocations) {
      const line =
        script.line + (script.source.slice(0, invocation.start).match(/\n/g) ?? []).length
      let containerNameIsSafe = false

      if (isContainerCommand(invocation, ['create', 'run'])) {
        const name = dockerContainerName(
          invocation.command,
          script.source.slice(0, invocation.start),
        )
        const hasUnscopedAssignment = name?.assignments.some(
          assignment =>
            !assignment.expandsVariables ||
            !hasJobScopedContainerName(assignment.value, matrixContext),
        )
        containerNameIsSafe = Boolean(
          name &&
          name.expandsVariables &&
          hasJobScopedContainerName(name.value, matrixContext) &&
          isSafeContainerNameWord(name.value) &&
          !hasUnscopedAssignment,
        )
        if (!containerNameIsSafe) {
          violations.push({
            file,
            line,
            message: 'container name is not unique to this job',
          })
        }
      }

      if (hasUnsafeDockerPublish(invocation, containerNameIsSafe)) {
        violations.push({ file, line, message: 'fixed host-port publishing' })
      }

      if (dockerManagementGroups.has(invocation.group) && invocation.subcommand === 'prune') {
        if (invocation.group === 'system') {
          violations.push({
            file,
            line,
            message: 'Docker system prune is not allowed',
          })
        } else if (!hasJobLabelFilter(invocation.arguments, matrixContext)) {
          violations.push({ file, line, message: 'unfiltered Docker prune' })
        }
      }
    }

    if (!removesEveryDockerContainer(invocations)) continue

    const removal = invocations.find(invocation => isContainerCommand(invocation, ['rm']))
    const line = script.line + (script.source.slice(0, removal.start).match(/\n/g) ?? []).length
    violations.push({ file, line, message: 'removing every Docker container' })
  }

  for (let index = 0; index < lines.length; index += 1) {
    if (isWorkflow) {
      const job = workflowJobs.find(candidate => index > candidate.start && index < candidate.end)
      if (job && !jobUsesInScopeRunner(lines, job.start, job.end)) continue
    }

    const mapping = yamlMappingEntry(lines[index])
    const inlinePorts = yamlInlineMappingValue(lines[index], 'ports')
    if (mapping?.key !== 'ports' && inlinePorts === undefined) continue

    const indent = mapping?.key === 'ports' ? mapping.indent : lines[index].match(/^\s*/)[0].length
    let block = mapping?.key === 'ports' ? mapping.value : inlinePorts
    for (let next = index + 1; next < lines.length; next += 1) {
      if (!lines[next].trim()) continue
      const nextIndent = lines[next].match(/^\s*/)[0].length
      if (nextIndent < indent || (nextIndent === indent && !/^\s*-(?:\s|$)/.test(lines[next]))) {
        break
      }
      block += `\n${lines[next]}`
    }

    if (hasFixedPortMapping(block) || hasFixedPublishedPort(block)) {
      violations.push({ file, line: index + 1, message: 'fixed host-port publishing' })
    }
  }

  return violations
}

async function listTextFiles(directory) {
  let entries
  try {
    entries = await readdir(directory, { withFileTypes: true })
  } catch (error) {
    if (error.code === 'ENOENT') return []
    throw error
  }

  const files = []
  for (const entry of entries) {
    const path = join(directory, entry.name)
    if (entry.isDirectory()) {
      files.push(...(await listTextFiles(path)))
    } else if (entry.isFile() && textExtensions.has(extname(path))) {
      files.push(path)
    }
  }
  return files
}

const inScopeRunnerLabels = new Set(['inference-x64', 'rari', 'ubuntu-latest'])

function runnerLabelIsInScope(label) {
  return (
    !label.startsWith('namespace-profile-') &&
    (inScopeRunnerLabels.has(label) || /\b(?:inference-x64|rari|ubuntu-latest)\b/.test(label))
  )
}

function yamlChildIndent(lines, parentIndex, end = lines.length) {
  const parentIndent = lines[parentIndex].match(/^\s*/)[0].length
  for (let index = parentIndex + 1; index < end; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (indent <= parentIndent) return undefined
    return indent
  }
  return undefined
}

function workflowJobRanges(lines) {
  const jobsIndex = lines.findIndex(line => /^\s*jobs:\s*(?:#.*)?$/.test(line))
  if (jobsIndex < 0) return []

  const jobsIndent = lines[jobsIndex].match(/^\s*/)[0].length
  let jobIndent
  for (let index = jobsIndex + 1; index < lines.length; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (indent <= jobsIndent) break
    if (yamlMappingEntry(line)) {
      jobIndent = indent
      break
    }
  }
  if (jobIndent === undefined) return []

  const jobs = []
  for (let index = jobsIndex + 1; index < lines.length; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (indent <= jobsIndent) break
    if (indent !== jobIndent || !/^(?:[\w.-]+|"[^"]+"|'[^']+'):\s*(?:#.*)?$/.test(line.trim())) {
      continue
    }

    let end = lines.length
    for (let next = index + 1; next < lines.length; next += 1) {
      const line = lines[next]
      if (!line.trim() || line.trimStart().startsWith('#')) continue
      if (line.match(/^\s*/)[0].length <= jobIndent) {
        end = next
        break
      }
    }
    let fieldIndent
    for (let field = index + 1; field < end; field += 1) {
      if (!lines[field].trim() || lines[field].trimStart().startsWith('#')) continue
      const fieldEntry = yamlMappingEntry(lines[field])
      if (!fieldEntry || fieldEntry.indent <= jobIndent) continue
      fieldIndent = Math.min(fieldIndent ?? fieldEntry.indent, fieldEntry.indent)
    }
    jobs.push({ start: index, end, indent: jobIndent, fieldIndent })
  }

  return jobs
}

function matrixValuesForJob(lines, jobStart, jobEnd, dimensionName) {
  const jobIndent = lines[jobStart].match(/^\s*/)[0].length
  const jobFieldIndent = yamlChildIndent(lines, jobStart, jobEnd) ?? jobIndent + 2
  let strategyIndent
  let strategyIndex
  let matrixIndent
  let matrixIndex
  let matrixFieldIndent

  for (let index = jobStart + 1; index < jobEnd; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (strategyIndent === undefined) {
      if (indent === jobFieldIndent && /^\s*strategy:\s*(?:#.*)?$/.test(line)) {
        strategyIndent = indent
        strategyIndex = index
      }
      continue
    }
    if (indent <= strategyIndent) break
    if (
      indent === yamlChildIndent(lines, strategyIndex, jobEnd) &&
      /^\s*matrix:\s*(?:#.*)?$/.test(line)
    ) {
      matrixIndent = indent
      matrixIndex = index
      matrixFieldIndent = yamlChildIndent(lines, matrixIndex, jobEnd) ?? matrixIndent + 2
      break
    }
  }
  if (matrixIndent === undefined) return undefined

  const matrixDimensions = new Map()
  let allMatrixDimensionsKnown = true
  const parseMatrixValues = value => {
    const trimmed = value.trim()
    if (!trimmed) return undefined
    if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
      const values = trimmed
        .slice(1, -1)
        .split(',')
        .map(item => yamlScalar(item.trim()))
      return values.every(item => item && !item.includes('$' + '{{')) ? values : undefined
    }
    if (
      trimmed.startsWith('{') ||
      trimmed.startsWith('*') ||
      trimmed.startsWith('&') ||
      trimmed.includes('$' + '{{')
    ) {
      return undefined
    }
    const scalar = yamlScalar(trimmed)
    return scalar ? [scalar] : undefined
  }

  for (let index = matrixIndex + 1; index < jobEnd; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (indent <= matrixIndent) break
    if (indent !== matrixFieldIndent) continue
    const entry = yamlMappingEntry(line)
    if (!entry || entry.key === 'include' || entry.key === 'exclude') continue

    let values = parseMatrixValues(entry.value)
    if (!entry.value.trim()) {
      values = []
      let foundListValue = false
      for (let next = index + 1; next < jobEnd; next += 1) {
        const child = lines[next]
        if (!child.trim() || child.trimStart().startsWith('#')) continue
        const childIndent = child.match(/^\s*/)[0].length
        if (childIndent <= indent) break
        if (childIndent !== yamlChildIndent(lines, index, jobEnd)) {
          values = undefined
          break
        }
        const item = child.trim().match(/^-(.+?)\s*(?:#.*)?$/)
        const itemValues =
          item && !/^[\w-]+\s*:/.test(item[1]) ? parseMatrixValues(item[1]) : undefined
        if (!itemValues) {
          values = undefined
          break
        }
        values.push(...itemValues)
        foundListValue = true
      }
      if (!foundListValue && values?.length === 0) values = undefined
    }
    if (!values) allMatrixDimensionsKnown = false
    else matrixDimensions.set(entry.key, values)
  }

  const values = []
  const includedValues = []
  const exclusionRecords = []
  let inExclude = false
  let inInclude = false
  let excludeItemsIndent
  let currentExcludeFields
  let foundDimension = false
  let unresolved = false

  const finishExclude = () => {
    if (currentExcludeFields?.length) {
      const record = new Map()
      for (const field of currentExcludeFields) {
        const fieldValues = parseMatrixValues(field.value)
        if (!fieldValues) {
          record.clear()
          break
        }
        record.set(field.key, fieldValues)
      }
      if (record.size === currentExcludeFields.length) exclusionRecords.push(record)
    }
    currentExcludeFields = undefined
  }

  for (let index = matrixIndex + 1; index < jobEnd; index += 1) {
    const line = lines[index]
    if (!line.trim() || line.trimStart().startsWith('#')) continue
    const indent = line.match(/^\s*/)[0].length
    if (indent <= matrixIndent) break
    const entry = yamlMappingEntry(line)
    if (indent === matrixFieldIndent) {
      finishExclude()
      inExclude = entry?.key === 'exclude'
      inInclude = entry?.key === 'include'
      excludeItemsIndent = inExclude ? yamlChildIndent(lines, index, jobEnd) : undefined
      if (inExclude) continue
    }

    if (inExclude) {
      if (indent === excludeItemsIndent && /^\s*-\s*/.test(line)) {
        finishExclude()
        currentExcludeFields = entry ? [{ key: entry.key, value: entry.value }] : []
      } else if (currentExcludeFields && indent > excludeItemsIndent && entry) {
        currentExcludeFields.push({ key: entry.key, value: entry.value })
      }
      continue
    }
    if (entry?.key !== dimensionName) continue

    foundDimension = true
    const value = entry.value.trim()
    const targetValues = inInclude ? includedValues : values
    if (value) {
      if (value.startsWith('[') && value.endsWith(']')) {
        targetValues.push(
          ...value
            .slice(1, -1)
            .split(',')
            .map(item => yamlScalar(item.trim())),
        )
      } else if (value.startsWith('{') || value.startsWith('*') || value.startsWith('&')) {
        unresolved = true
      } else {
        targetValues.push(yamlScalar(value))
      }
      continue
    }

    let foundListValue = false
    for (let next = index + 1; next < jobEnd; next += 1) {
      const child = lines[next]
      if (!child.trim() || child.trimStart().startsWith('#')) continue
      const childIndent = child.match(/^\s*/)[0].length
      if (childIndent <= indent) break
      const item = child.trim().match(/^-\s+(.+?)\s*(?:#.*)?$/)
      if (!item || /^[\w-]+\s*:/.test(item[1])) continue
      targetValues.push(yamlScalar(item[1]))
      foundListValue = true
    }
    if (!foundListValue) unresolved = true
  }

  finishExclude()

  if (
    !foundDimension ||
    (values.length === 0 && includedValues.length === 0) ||
    [...values, ...includedValues].some(value => value.includes('$' + '{{'))
  ) {
    unresolved = true
  }
  if (unresolved) return undefined

  const survivingValues = new Set()
  const dimensions = [...matrixDimensions.entries()]
  const combinationCount = dimensions.reduce((count, [, dimensionValues]) => {
    return count * dimensionValues.length
  }, 1)
  if (allMatrixDimensionsKnown && matrixDimensions.has(dimensionName) && combinationCount <= 4096) {
    const combinations = []
    const expand = (dimensionIndex, combination) => {
      if (dimensionIndex === dimensions.length) {
        combinations.push(combination)
        return
      }
      const [name, dimensionValues] = dimensions[dimensionIndex]
      for (const value of dimensionValues) {
        expand(dimensionIndex + 1, { ...combination, [name]: value })
      }
    }
    expand(0, {})

    for (const value of values) {
      const matching = combinations.filter(combination => combination[dimensionName] === value)
      if (
        matching.length === 0 ||
        matching.some(
          combination =>
            !exclusionRecords.some(
              record =>
                [...record.keys()].every(key => matrixDimensions.has(key)) &&
                [...record.entries()].every(([key, excluded]) =>
                  excluded.includes(combination[key]),
                ),
            ),
        )
      ) {
        survivingValues.add(value)
      }
    }
  } else {
    for (const value of values) {
      const removedBySingleAxisExclusion = exclusionRecords.some(
        record =>
          record.size === 1 &&
          record.has(dimensionName) &&
          record.get(dimensionName).includes(value),
      )
      if (!removedBySingleAxisExclusion) survivingValues.add(value)
    }
  }

  return [...survivingValues, ...includedValues]
}

function jobUsesInScopeRunner(lines, jobStart, jobEnd) {
  if (jobStart < 0) return false

  const jobIndent = lines[jobStart].match(/^\s*/)[0].length
  const runnerIndent = yamlChildIndent(lines, jobStart, jobEnd) ?? jobIndent + 2
  let hasRunner = false
  for (let index = jobStart + 1; index < jobEnd; index += 1) {
    const match = lines[index].match(/^(\s*)runs-on:\s*(.*?)\s*$/)
    if (!match || match[1].length !== runnerIndent) continue
    hasRunner = true

    const runnerValues = []
    if (match[2]) {
      const value = match[2].trim()
      const values =
        value.startsWith('[') && value.endsWith(']') ? value.slice(1, -1).split(',') : [value]
      runnerValues.push(...values.map(label => yamlScalar(label.trim())))
    } else {
      for (let next = index + 1; next < jobEnd; next += 1) {
        const line = lines[next]
        if (line.trim() && line.match(/^\s*/)[0].length <= runnerIndent) break
        const item = line.trim().match(/^-(?:\s+|$)(.*?)\s*(?:#.*)?$/)
        if (item) runnerValues.push(yamlScalar(item[1].trim()))
      }
    }

    const labels = runnerValues.flatMap(value => {
      const matrixReference = value.match(/^\$\{\{\s*matrix\.([\w-]+)\s*\}\}$/)
      if (matrixReference) {
        const values = matrixValuesForJob(lines, jobStart, jobEnd, matrixReference[1])
        if (!values) {
          throw new Error(
            'Cannot statically resolve workflow runner matrix "' + matrixReference[1] + '"',
          )
        }
        return values
      }
      if (value.includes('$' + '{{')) {
        throw new Error('Cannot statically resolve workflow runner "' + value + '"')
      }
      return [value]
    })
    return labels.some(runnerLabelIsInScope)
  }

  return !hasRunner
}

function isInScopeWorkflow(source) {
  const lines = source.split(/\r?\n/)
  return workflowJobRanges(lines).some(({ start, end, fieldIndent }) => {
    const hasRunner = lines
      .slice(start + 1, end)
      .some(
        line =>
          yamlMappingEntry(line)?.key === 'runs-on' &&
          yamlMappingEntry(line).indent === fieldIndent,
      )
    return hasRunner && jobUsesInScopeRunner(lines, start, end)
  })
}

function normalizeShellContinuations(source) {
  return source.replace(/\\(?:\r\n|\n|\r)[\t ]*/g, ' ')
}

function nestedShellCommandTexts(source, file) {
  const shellInterpreters = new Set(['bash', 'dash', 'ksh', 'sh', 'zsh'])
  const commandTexts = []

  for (const segment of shellCommandSegments(source)) {
    const words = shellWords(segment.source)
    const commandWordStarts = shellCommandWordStarts(segment.source)
    const hasInterpreterCommand = words.some(word => {
      if (!commandWordStarts.has(word.start)) return false
      const command = commandWord(decodeShellWord(word.value).value).split('/').at(-1)
      return shellInterpreters.has(command)
    })
    if (!hasInterpreterCommand) continue

    commandTexts.push(
      ...invokedShellScriptPaths(segment.source, file, new Map())
        .filter(script => typeof script.commandText === 'string')
        .map(({ commandText, commandStart, commandTextStart, commandTextEnd }) => ({
          commandText,
          commandStart,
          commandTextStart,
          commandTextEnd,
        })),
    )
  }

  return commandTexts
}

function nestedShellDirectoryChangeContexts(source, file, visited = new Set()) {
  const contexts = []

  for (const word of shellWords(source)) {
    const commandText = decodeShellWord(word.value).value
    if (!/\s/.test(commandText) || visited.has(commandText)) continue
    visited.add(commandText)

    if (
      hasDockerComposeCommand(commandText, new Set(), file) &&
      shellCommandSegments(commandText).some(
        segment => shellDirectoryChange(segment.source).kind !== 'none',
      )
    ) {
      contexts.push(commandText)
    }
    contexts.push(...nestedShellDirectoryChangeContexts(commandText, file, visited))
  }

  return contexts
}

function hasShellSourceCommand(source) {
  const commandWordStarts = shellCommandWordStarts(source)
  return shellWords(source).some(
    word =>
      commandWordStarts.has(word.start) &&
      ['.', 'source'].includes(commandWord(decodeShellWord(word.value).value)),
  )
}

function shellEvalCommandTexts(source) {
  const commandTexts = []
  for (const segment of shellCommandSegments(source)) {
    const words = shellWords(segment.source)
    const commandWordStarts = shellCommandWordStarts(segment.source)
    for (let index = 0; index < words.length; index += 1) {
      if (!commandWordStarts.has(words[index].start)) continue
      if (commandWord(decodeShellWord(words[index].value).value) !== 'eval') continue

      const arguments_ = []
      for (let argument = index + 1; argument < words.length; argument += 1) {
        const value = decodeShellWord(words[argument].value).value
        if (isShellControlOperator(value)) break
        arguments_.push(value)
      }
      if (arguments_.length > 0) commandTexts.push(arguments_.join(' '))
    }
  }
  return commandTexts
}

function hasEvaluatedShellSourceCommand(source, visited = new Set()) {
  if (visited.has(source)) return false
  visited.add(source)
  return shellEvalCommandTexts(source).some(
    commandText =>
      hasShellSourceCommand(commandText) || hasEvaluatedShellSourceCommand(commandText, visited),
  )
}

function hasDockerComposeCommand(source, visiting = new Set(), file = '<shell command>') {
  source = normalizeShellContinuations(source)
  if (visiting.has(source)) return false
  visiting.add(source)

  if (
    dockerInvocations(source, {
      checkUnresolvedCommands: false,
    }).some(invocation => invocation.subcommand === 'compose')
  ) {
    visiting.delete(source)
    return true
  }

  const found = nestedShellCommandTexts(source, file).some(({ commandText }) =>
    hasDockerComposeCommand(commandText, visiting, file),
  )
  visiting.delete(source)
  return found
}

function dockerComposeCommandCount(source, active = new Set(), file = '<shell command>') {
  source = normalizeShellContinuations(source)
  if (active.has(source)) return 0
  active.add(source)

  const directCount = dockerInvocations(source, {
    checkUnresolvedCommands: false,
  }).filter(invocation => invocation.subcommand === 'compose').length
  const nestedCount = nestedShellCommandTexts(source, file).reduce(
    (count, { commandText }) => count + dockerComposeCommandCount(commandText, active, file),
    0,
  )
  active.delete(source)
  return directCount + nestedCount
}

function shellCommandSegments(source) {
  source = normalizeShellContinuations(source)
  const segments = []
  let current = ''
  let separatorBefore
  let groupDepth = 0
  let groupDepthAtStart = 0
  let quote
  let escaped = false
  let wordStarted = false
  let currentWord = ''
  let currentWordIsLiteral = true
  let insideDoubleBracketTest = false
  let segmentStartsInsideDoubleBracketTest = false
  let segmentContainsDoubleBracketToken = false
  let commandPosition = true
  const cases = []
  const compoundStatements = []
  const functionScopes = []
  const functionParenCandidates = []
  const executionSubstitutionDepths = []
  const shellFunctionReservedWords = new Set([
    'case',
    'do',
    'done',
    'elif',
    'else',
    'esac',
    'fi',
    'for',
    'function',
    'if',
    'in',
    'select',
    'then',
    'time',
    'until',
    'while',
  ])
  let functionDefinitionPending = false
  let functionNameAwaitingParen = false
  let currentSegmentIsConditional = false

  const finishWord = () => {
    if (!wordStarted) return

    const completedFunctionName =
      commandPosition &&
      currentWordIsLiteral &&
      /^[A-Za-z_][A-Za-z0-9_]*$/.test(currentWord) &&
      !shellFunctionReservedWords.has(currentWord)
    const caseState = cases.at(-1)
    if (currentWordIsLiteral && currentWord === '[[') {
      segmentContainsDoubleBracketToken = true
      if (commandPosition) insideDoubleBracketTest = true
      commandPosition = false
    } else if (insideDoubleBracketTest && currentWordIsLiteral && currentWord === ']]') {
      insideDoubleBracketTest = false
      commandPosition = false
    } else if (functionDefinitionPending && currentWordIsLiteral && currentWord === '{') {
      functionDefinitionPending = false
      functionScopes.push({ braceDepth: 1 })
      compoundStatements.push('function')
      commandPosition = true
    } else if (
      functionScopes.length > 0 &&
      commandPosition &&
      currentWordIsLiteral &&
      currentWord === '{'
    ) {
      functionScopes.at(-1).braceDepth += 1
      commandPosition = true
    } else if (
      functionScopes.length > 0 &&
      commandPosition &&
      currentWordIsLiteral &&
      currentWord === '}'
    ) {
      const functionScope = functionScopes.at(-1)
      functionScope.braceDepth -= 1
      if (functionScope.braceDepth === 0) {
        functionScopes.pop()
        const compoundIndex = compoundStatements.lastIndexOf('function')
        if (compoundIndex >= 0) compoundStatements.splice(compoundIndex, 1)
      }
      commandPosition = false
    } else if (caseState?.phase === 'pattern' && currentWordIsLiteral && currentWord === 'esac') {
      cases.pop()
      commandPosition = false
    } else if (caseState?.phase === 'subject') {
      caseState.phase = 'in'
    } else if (caseState?.phase === 'in') {
      caseState.phase = currentWordIsLiteral && currentWord === 'in' ? 'pattern' : 'body'
    } else if (caseState?.phase !== 'pattern') {
      if (commandPosition && currentWordIsLiteral && currentWord === 'case') {
        cases.push({ phase: 'subject', patternParentheses: 0, inPatternBracket: false })
        commandPosition = false
      } else if (commandPosition && currentWordIsLiteral && currentWord === 'function') {
        functionDefinitionPending = true
        commandPosition = true
      } else if (
        commandPosition &&
        currentWordIsLiteral &&
        ['for', 'if', 'select', 'until', 'while'].includes(currentWord)
      ) {
        compoundStatements.push(currentWord)
        commandPosition = true
      } else if (
        commandPosition &&
        currentWordIsLiteral &&
        (currentWord === 'fi' || currentWord === 'done')
      ) {
        const compoundTypes = currentWord === 'fi' ? ['if'] : ['for', 'select', 'until', 'while']
        for (let index = compoundStatements.length - 1; index >= 0; index -= 1) {
          if (compoundTypes.includes(compoundStatements[index])) {
            compoundStatements.splice(index, 1)
            break
          }
        }
        commandPosition = false
      } else if (commandPosition && currentWordIsLiteral && currentWord === 'esac') {
        if (cases.length > 0) cases.pop()
        commandPosition = false
      } else {
        commandPosition =
          currentWordIsLiteral &&
          ['do', 'elif', 'else', 'if', 'then', 'time', 'until', 'while', '{', '!'].includes(
            currentWord,
          )
      }
    }

    functionNameAwaitingParen = completedFunctionName
    currentWord = ''
    currentWordIsLiteral = true
    wordStarted = false
  }

  const pushSegment = separatorAfter => {
    finishWord()
    segments.push({
      source: current,
      separatorBefore,
      separatorAfter,
      groupDepth: groupDepthAtStart,
      conditional: currentSegmentIsConditional || compoundStatements.length > 0 || cases.length > 0,
      testExpression: segmentStartsInsideDoubleBracketTest,
      containsDoubleBracketToken: segmentContainsDoubleBracketToken,
      executionSubstitution: executionSubstitutionDepths.some(depth => depth <= groupDepthAtStart),
    })
    current = ''
    separatorBefore = separatorAfter
    groupDepthAtStart = groupDepth
    currentSegmentIsConditional = compoundStatements.length > 0 || cases.length > 0
    segmentStartsInsideDoubleBracketTest = insideDoubleBracketTest
    segmentContainsDoubleBracketToken = false
    if (functionDefinitionPending && separatorAfter !== '\n') functionDefinitionPending = false
  }

  for (let index = 0; index < source.length; index += 1) {
    const character = source[index]
    if (escaped) {
      current += character
      escaped = false
      wordStarted = true
      continue
    }
    if (character === '\\' && quote !== "'") {
      current += character
      escaped = true
      currentWordIsLiteral = false
      wordStarted = true
      continue
    }
    if (quote) {
      current += character
      if (character === quote) quote = undefined
      currentWordIsLiteral = false
      wordStarted = true
      continue
    }
    if (character === '"' || character === "'") {
      quote = character
      current += character
      currentWordIsLiteral = false
      wordStarted = true
      continue
    }
    if (functionNameAwaitingParen && !/\s/.test(character) && character !== '(') {
      functionNameAwaitingParen = false
    }
    const caseState = cases.at(-1)
    if (caseState?.phase === 'pattern') {
      if (character === '[' && !caseState.inPatternBracket) {
        caseState.inPatternBracket = true
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
      if (character === ']' && caseState.inPatternBracket) {
        caseState.inPatternBracket = false
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
      if (character === '(' && !caseState.inPatternBracket) {
        caseState.patternParentheses += 1
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
      if (character === ')' && caseState.inPatternBracket) {
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
      if (character === ')' && caseState.patternParentheses > 0) {
        caseState.patternParentheses -= 1
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
      if (character === ')' && caseState.patternParentheses === 0) {
        caseState.phase = 'body'
        pushSegment('case-pattern')
        commandPosition = true
        continue
      }
      if (character === '|') {
        current += character
        currentWordIsLiteral = false
        wordStarted = true
        continue
      }
    }
    if (character === '(' || character === ')') {
      const startsExecutionSubstitution =
        character === '(' &&
        ((source.startsWith('$(', index - 1) && source[index + 1] !== '(') ||
          ((source[index - 1] === '<' || source[index - 1] === '>') &&
            source[index - 2] !== '<' &&
            source[index - 2] !== '>'))
      let functionDefinitionEnd = false
      if (character === '(') {
        functionParenCandidates.push(
          functionNameAwaitingParen ||
            (commandPosition &&
              currentWordIsLiteral &&
              /^[A-Za-z_][A-Za-z0-9_]*$/.test(currentWord) &&
              !shellFunctionReservedWords.has(currentWord)),
        )
        functionNameAwaitingParen = false
      } else {
        functionDefinitionEnd = functionParenCandidates.pop() ?? false
      }
      pushSegment(character)
      groupDepth = Math.max(0, groupDepth + (character === '(' ? 1 : -1))
      if (startsExecutionSubstitution) executionSubstitutionDepths.push(groupDepth)
      while (executionSubstitutionDepths.at(-1) > groupDepth) executionSubstitutionDepths.pop()
      groupDepthAtStart = groupDepth
      commandPosition = true
      if (functionDefinitionEnd) functionDefinitionPending = true
      continue
    }
    if (character === '#' && !wordStarted) {
      while (index < source.length && source[index] !== '\n' && source[index] !== '\r') {
        index += 1
      }
      pushSegment('\n')
      commandPosition = true
      continue
    }
    if (character === '\n' || character === '\r' || character === ';' || character === '|') {
      let separator = character === '\n' || character === '\r' ? '\n' : character
      if (character === ';' && cases.at(-1)?.phase === 'body') {
        const caseTerminator = source.slice(index).match(/^;;&|^;;|^;&/)
        if (caseTerminator) {
          separator = caseTerminator[0]
          index += separator.length - 1
          cases.at(-1).phase = 'pattern'
        }
      }
      if (character === '|' && source[index + 1] === '|') {
        separator = '||'
        index += 1
      }
      pushSegment(separator)
      commandPosition = true
      continue
    }
    if (character === '&') {
      let separator = '&'
      if (source[index + 1] === '&') {
        separator = '&&'
        index += 1
      }
      pushSegment(separator)
      commandPosition = true
      continue
    }
    if (/\s/.test(character)) {
      finishWord()
    } else {
      wordStarted = true
      currentWord += character
      if (character === '$' || character === '`') currentWordIsLiteral = false
    }
    current += character
  }

  finishWord()
  segments.push({
    source: current,
    separatorBefore,
    groupDepth: groupDepthAtStart,
    conditional: currentSegmentIsConditional || compoundStatements.length > 0 || cases.length > 0,
    testExpression: segmentStartsInsideDoubleBracketTest,
    containsDoubleBracketToken: segmentContainsDoubleBracketToken,
    executionSubstitution: executionSubstitutionDepths.some(depth => depth <= groupDepthAtStart),
  })
  return segments
}

function hasComposeCommandInShellGroupAfter(segments, startIndex, groupDepth) {
  for (let index = startIndex + 1; index < segments.length; index += 1) {
    const segment = segments[index]
    if (segment.groupDepth < groupDepth) return false
    if (hasDockerComposeCommand(segment.source)) return true
    if (segment.groupDepth === groupDepth && segment.separatorAfter === ')') return false
  }
  return false
}

function shellDirectoryChange(segment) {
  const tokens = shellTokens(segment)
  const words = tokens.map(({ value }) => decodeShellWord(value).value)
  if (words.length === 0) return { kind: 'none' }
  const directoryBuiltins = new Set(['cd', 'popd', 'pushd'])

  const shellControlWords = new Set([
    'case',
    'do',
    'elif',
    'else',
    'esac',
    'for',
    'function',
    'if',
    'select',
    'then',
    'until',
    'while',
    '!',
    '{',
    '}',
  ])
  if (shellControlWords.has(commandWord(words[0]))) {
    return words.slice(1).some(word => directoryBuiltins.has(commandWord(word)))
      ? { kind: 'unknown' }
      : { kind: 'none' }
  }
  if (
    tokens[0].value === ')' &&
    words.slice(1).some(word => directoryBuiltins.has(commandWord(word)))
  ) {
    return { kind: 'unknown' }
  }

  let commandIndex = 0
  while (/^[A-Za-z_][A-Za-z0-9_]*=/.test(words[commandIndex] ?? '')) commandIndex += 1
  const command = commandWord(words[commandIndex] ?? '')
  if (command !== 'cd') {
    if (
      ['builtin', 'command', 'eval', 'source', 'time'].includes(command) &&
      directoryBuiltins.has(commandWord(words[commandIndex + 1] ?? ''))
    ) {
      return { kind: 'unknown' }
    }
    if (directoryBuiltins.has(command)) return { kind: 'unknown' }
    return { kind: 'none' }
  }
  if (/[$`(){}]/.test(tokens[commandIndex].value)) return { kind: 'unknown' }

  const args = words.slice(commandIndex + 1)
  let index = 0
  while (args[index] === '-L' || args[index] === '-P') index += 1
  const endedOptions = args[index] === '--'
  if (endedOptions) index += 1
  if (index !== args.length - 1) return { kind: 'unknown' }

  const target = args[index]
  if (
    !target ||
    target === '-' ||
    (target.startsWith('-') && !endedOptions) ||
    target.startsWith('~') ||
    /[$`*?]/.test(target)
  ) {
    return { kind: 'unknown' }
  }
  return { kind: 'target', target }
}

async function composeCommandInvocations(
  source,
  initialWorkingDirectory,
  file,
  initialComposeFileExported = false,
  initialShellComposeFile,
) {
  const invocations = []
  let workingDirectory = initialWorkingDirectory
  let workingDirectoryKnown = true
  let workingDirectoryCause
  let shellComposeFile = initialShellComposeFile
  let shellComposeFileExported = initialComposeFileExported
  const segments = shellCommandSegments(source)

  for (let segmentIndex = 0; segmentIndex < segments.length; segmentIndex += 1) {
    const {
      source: segment,
      separatorBefore,
      separatorAfter,
      groupDepth,
      conditional,
    } = segments[segmentIndex]
    const cd = shellDirectoryChange(segment)
    if (groupDepth > 0 && cd.kind !== 'none') {
      if (hasComposeCommandInShellGroupAfter(segments, segmentIndex, groupDepth)) {
        throw new Error(`Cannot statically resolve shell working directory in ${file}`)
      }
      continue
    }
    if (conditional && cd.kind !== 'none') {
      workingDirectoryKnown = false
      workingDirectoryCause = new Error('Conditional shell directory change')
    } else if (cd.kind === 'unknown') workingDirectoryKnown = false
    if (!conditional && cd.kind === 'target') {
      if (separatorBefore === '||' || separatorBefore === '&&' || separatorAfter === '||') {
        workingDirectoryKnown = false
      } else if (
        separatorBefore !== '|' &&
        separatorBefore !== '&' &&
        separatorAfter !== '|' &&
        (separatorAfter !== '&' || separatorAfter === '&&')
      ) {
        const nextWorkingDirectory = resolve(workingDirectory, cd.target)
        try {
          if (!(await stat(nextWorkingDirectory)).isDirectory()) {
            workingDirectoryKnown = false
            workingDirectoryCause = new Error(`Not a directory: ${nextWorkingDirectory}`)
          } else {
            workingDirectory = nextWorkingDirectory
          }
        } catch (error) {
          workingDirectoryKnown = false
          workingDirectoryCause = error
        }
      }
    }

    const commandTexts = nestedShellCommandTexts(segment, file)
    const nestedCommandRanges = commandTexts
      .filter(
        ({ commandTextStart, commandTextEnd }) =>
          Number.isInteger(commandTextStart) && Number.isInteger(commandTextEnd),
      )
      .map(({ commandTextStart, commandTextEnd }) => ({
        start: commandTextStart,
        end: commandTextEnd,
      }))

    for (const command of dockerInvocations(segment, { checkUnresolvedCommands: false })) {
      if (
        nestedCommandRanges.some(range => command.start >= range.start && command.start < range.end)
      ) {
        continue
      }
      if (command.subcommand === 'compose') {
        if (!workingDirectoryKnown) {
          throw new Error(`Cannot statically resolve shell working directory in ${file}`, {
            cause: workingDirectoryCause,
          })
        }
        const inlineComposeFile = shellComposeFileAssignmentBefore(segment, command.start)
        invocations.push({
          command,
          segment,
          workingDirectory,
          shellComposeFile: inlineComposeFile ?? shellComposeFile,
        })
      }
    }

    const scannedCommandTexts = new Set(
      commandTexts.map(({ commandText }) => normalizeShellContinuations(commandText)),
    )
    const hasUnscannedDirectoryChange = nestedShellDirectoryChangeContexts(segment, file).some(
      commandText => !scannedCommandTexts.has(normalizeShellContinuations(commandText)),
    )
    if (hasUnscannedDirectoryChange) {
      throw new Error(`Cannot statically resolve nested shell working directory in ${file}`)
    }

    const sourcesScript = hasShellSourceCommand(segment)
    if (hasEvaluatedShellSourceCommand(segment)) {
      throw new Error('Cannot statically resolve sourced shell command in ' + file)
    }
    const hasLaterComposeCommand = segments
      .slice(segmentIndex + 1)
      .some(next => hasDockerComposeCommand(next.source, new Set(), file))
    if (sourcesScript && hasLaterComposeCommand) {
      throw new Error(`Cannot statically resolve COMPOSE_FILE state from sourced script in ${file}`)
    }
    for (const { commandText, commandStart } of commandTexts) {
      const inlineComposeFile = shellComposeFileAssignmentBefore(segment, commandStart)
      invocations.push(
        ...(await composeCommandInvocations(
          commandText,
          workingDirectory,
          file,
          inlineComposeFile ? true : shellComposeFileExported,
          inlineComposeFile ?? shellComposeFile,
        )),
      )
    }

    const persistentComposeFile = shellPersistentComposeFileAssignment(
      segment,
      conditional,
      shellComposeFileExported,
    )
    if (persistentComposeFile) {
      shellComposeFile = persistentComposeFile
      shellComposeFileExported = persistentComposeFile.exported
    }
  }
  return invocations
}

function composeFileReferences(commandArguments, source) {
  const references = []
  const tokens = shellTokens(commandArguments)
  const discoveryOption = tokens
    .map(token => unquoteShellToken(token.value))
    .find(token => /^--(?:env-file|project-directory)(?:=|$)/.test(token))
  if (discoveryOption) {
    throw new Error(
      `Cannot statically resolve Compose option "${discoveryOption.split('=')[0]}" in ${source}`,
    )
  }

  for (let index = 0; index < tokens.length; index += 1) {
    const token = unquoteShellToken(tokens[index].value)
    const word = commandWord(tokens[index].value)
    if (composeSubcommands.has(word)) break
    if (/[$`]/.test(tokens[index].value)) {
      const attachedOption = decodeShellWord(tokens[index].value).value.match(/^(-[^=]+)=/)?.[1]
      const isKnownOptionValue =
        attachedOption &&
        composeGlobalOptionsWithValue.has(attachedOption) &&
        attachedOption !== '--env-file' &&
        attachedOption !== '--project-directory'
      if (!isKnownOptionValue) {
        throw new Error(`Cannot statically resolve Compose option arguments in ${source}`)
      }
    }

    let reference

    if (token === '-f' || token === '--file') {
      if (!tokens[index + 1]) {
        throw new Error(`Cannot statically resolve explicit Compose file option in ${source}`)
      }
      reference = unquoteShellToken(tokens[++index].value)
    } else if (token.startsWith('--file=')) {
      reference = token.slice('--file='.length)
    } else if (token.startsWith('--file')) {
      throw new Error(
        `Cannot statically resolve explicit Compose file option "${token}" in ${source}`,
      )
    } else if (token.startsWith('-f') && token.length > 2) {
      reference = token.slice(2).replace(/^=/, '')
    } else if (composeGlobalOptionsWithValue.has(token)) {
      if (!tokens[index + 1]) {
        throw new Error(`Cannot statically resolve Compose option "${token}" in ${source}`)
      }
      index += 1
    } else if (token.startsWith('-')) {
      continue
    } else {
      continue
    }

    if (reference !== undefined) {
      if (!reference) {
        throw new Error(`Cannot statically resolve explicit Compose file option in ${source}`)
      }
      references.push(reference)
    }
  }
  return references
}

function isLiteralComposeFileReference(reference) {
  return !/[$`*?]/.test(reference) && !reference.startsWith('~')
}

function yamlScalar(value) {
  const trimmed = value.trim()
  if (trimmed.startsWith('"') || trimmed.startsWith("'")) {
    const quote = trimmed[0]
    const end = trimmed.lastIndexOf(quote)
    if (
      end > 0 &&
      (end === trimmed.length - 1 ||
        trimmed
          .slice(end + 1)
          .trimStart()
          .startsWith('#'))
    ) {
      return trimmed.slice(1, end)
    }
  }
  return trimmed.replace(/\s+#.*$/, '')
}

function yamlMappingEntry(line) {
  const match = line.match(
    /^(\s*)(?:-\s*)?(?:"([^"]+)"|'([^']+)'|([A-Za-z_][\w-]*))\s*:(?=\s|$|[\[{])\s*(.*)$/,
  )
  if (!match) return undefined
  return {
    indent: match[1].length,
    key: match[2] ?? match[3] ?? match[4],
    value: match[5],
  }
}

function yamlInlineMappingValue(line, key) {
  const keyPattern = `(?:"${key}"|'${key}'|${key})`
  const match = line.match(new RegExp(`(?:^|[{,])\\s*${keyPattern}\\s*:\\s*(.*)$`))
  return match?.[1]
}

function yamlFlowMappingEntries(value) {
  const trimmed = value.trim()
  if (!trimmed.startsWith('{')) return undefined

  const entries = []
  let start = 1
  let depth = 0
  let quote
  let closeIndex = -1
  for (let index = 1; index < trimmed.length; index += 1) {
    const character = trimmed[index]
    if (quote) {
      if (quote === '"' && character === '\\') {
        index += 1
      } else if (character === quote) {
        if (quote === "'" && trimmed[index + 1] === "'") {
          index += 1
        } else {
          quote = undefined
        }
      }
      continue
    }

    if (character === '"' || character === "'") {
      quote = character
    } else if (character === '{' || character === '[') {
      depth += 1
    } else if (character === '}' && depth === 0) {
      entries.push(trimmed.slice(start, index))
      closeIndex = index
      break
    } else if (character === '}' || character === ']') {
      depth -= 1
    } else if (character === ',' && depth === 0) {
      entries.push(trimmed.slice(start, index))
      start = index + 1
    }
  }
  if (closeIndex < 0 || !/^\s*(?:#.*)?$/.test(trimmed.slice(closeIndex + 1))) return undefined

  const environment = {}
  for (const entry of entries) {
    if (!entry.trim()) continue
    const match = entry.match(/^\s*(?:"([^"]+)"|'([^']+)'|([A-Za-z_][\w-]*))\s*:\s*(.*?)\s*$/)
    if (!match) return undefined
    environment[match[1] ?? match[2] ?? match[3]] = yamlScalar(match[4])
  }
  return environment
}

function yamlEnvironment(lines, start, end, environmentIndent) {
  const environment = {}

  for (let index = start; index < end; index += 1) {
    const match = lines[index].match(/^(\s*)env:\s*(.*?)\s*$/)
    const isFirstStepField = index === start && match?.[1].length === 0 && environmentIndent > 0
    if (!match || (match[1].length !== environmentIndent && !isFirstStepField)) continue
    if (match[2].trim().startsWith('{')) {
      let flowValue = match[2].trim()
      let next = index + 1
      let flowEnvironment = yamlFlowMappingEntries(flowValue)
      while (!flowEnvironment && next < end) {
        const line = lines[next]
        const indent = line.match(/^\s*/)[0].length
        if (line.trim() && indent <= environmentIndent && !line.trimStart().startsWith('}')) {
          break
        }
        flowValue += `\n${line.trim()}`
        next += 1
        flowEnvironment = yamlFlowMappingEntries(flowValue)
      }
      if (flowEnvironment) {
        Object.assign(environment, flowEnvironment)
      } else {
        environment.COMPOSE_FILE = undefined
      }
      index = next - 1
      continue
    }
    if (match[2].trim() && !match[2].trim().startsWith('#')) continue

    for (let next = index + 1; next < end; next += 1) {
      const line = lines[next]
      if (line.trimStart().startsWith('#')) continue
      if (line.trim() && line.match(/^\s*/)[0].length <= environmentIndent) break
      const variable = line.match(/^\s*["']?([A-Za-z_][\w-]*)["']?:\s*(.*?)\s*$/)
      if (variable && line.match(/^\s*/)[0].length === environmentIndent + 2) {
        environment[variable[1]] = yamlScalar(variable[2])
      }
    }
  }

  return environment
}

function defaultRunWorkingDirectory(lines, start, end, defaultsIndent) {
  for (let index = start; index < end; index += 1) {
    const defaultsMatch = lines[index].match(/^(\s*)defaults:\s*(?:#.*)?$/)
    if (!defaultsMatch || defaultsMatch[1].length !== defaultsIndent) continue

    for (let next = index + 1; next < end; next += 1) {
      const line = lines[next]
      if (line.trim() && line.match(/^\s*/)[0].length <= defaultsIndent) break
      const indent = line.match(/^\s*/)[0].length
      if (indent !== defaultsIndent + 2 || !/^\s*run:\s*(?:#.*)?$/.test(line)) continue

      for (let runLine = next + 1; runLine < end; runLine += 1) {
        const runLineText = lines[runLine]
        if (runLineText.trim() && runLineText.match(/^\s*/)[0].length <= indent) break
        const workingDirectory = runLineText.match(/^\s*working-directory:\s*(.*?)\s*$/)
        if (workingDirectory) return yamlScalar(workingDirectory[1])
      }
    }
  }

  return undefined
}

function workflowSteps(source) {
  const lines = source.split(/\r?\n/)
  const steps = []
  const jobs = workflowJobRanges(lines)
  const workflowDefault = defaultRunWorkingDirectory(lines, 0, lines.length, 0)
  const workflowEnvironment = yamlEnvironment(lines, 0, lines.length, 0)

  for (let index = 0; index < lines.length; index += 1) {
    const stepsMatch = lines[index].match(/^(\s*)steps:\s*(?:#.*)?$/)
    if (!stepsMatch) continue

    const stepsIndent = stepsMatch[1].length
    let stepIndent
    for (let next = index + 1; next < lines.length; next += 1) {
      const line = lines[next]
      if (!line.trim() || line.trimStart().startsWith('#')) continue

      const indent = line.match(/^\s*/)[0].length
      if (indent < stepsIndent || (indent === stepsIndent && !/^\s*-\s*/.test(line))) break
      if (/^\s*-\s*/.test(line)) {
        stepIndent = indent
        break
      }
    }
    if (stepIndent === undefined) continue
    const stepFieldIndent = stepIndent + 2

    const job = jobs.find(candidate => index > candidate.start && index < candidate.end)
    if (!job) continue
    const { start: jobStart, end: jobEnd, fieldIndent } = job
    const jobDefault =
      fieldIndent === undefined
        ? undefined
        : defaultRunWorkingDirectory(lines, jobStart + 1, jobEnd, fieldIndent)
    const jobEnvironment = yamlEnvironment(lines, jobStart + 1, jobEnd, fieldIndent)
    const inScope = jobUsesInScopeRunner(lines, jobStart, jobEnd)
    let block = []
    let blockLineIndexes = []
    for (let next = index + 1; next < lines.length; next += 1) {
      const line = lines[next]
      if (line.trimStart().startsWith('#')) {
        if (block.length > 0) {
          block.push(line)
          blockLineIndexes.push(next)
        }
        continue
      }
      const indent = line.match(/^\s*/)[0].length
      const itemAtStepsIndent =
        stepIndent === stepsIndent && indent === stepsIndent && /^\s*-\s*/.test(line)
      if (line.trim() && (indent < stepsIndent || (indent === stepsIndent && !itemAtStepsIndent))) {
        break
      }

      if (line.trim() && indent === stepIndent && /^\s*-\s*/.test(line)) {
        if (block.length > 0) {
          steps.push({
            lines: block,
            lineIndexes: blockLineIndexes,
            jobId: jobStart,
            inScope,
            defaultWorkingDirectory: jobDefault ?? workflowDefault,
            environment: {
              ...workflowEnvironment,
              ...jobEnvironment,
              ...yamlEnvironment(block, 0, block.length, stepFieldIndent),
            },
          })
        }
        block = [line.replace(/^\s*-\s?/, '')]
        blockLineIndexes = [next]
      } else if (block.length > 0) {
        block.push(line)
        blockLineIndexes.push(next)
      }
    }
    if (block.length > 0) {
      steps.push({
        lines: block,
        lineIndexes: blockLineIndexes,
        jobId: jobStart,
        inScope,
        defaultWorkingDirectory: jobDefault ?? workflowDefault,
        environment: {
          ...workflowEnvironment,
          ...jobEnvironment,
          ...yamlEnvironment(block, 0, block.length, stepFieldIndent),
        },
      })
    }
  }

  const resolvedSteps = steps.map(
    ({ lines: linesInStep, lineIndexes, jobId, inScope, defaultWorkingDirectory, environment }) => {
      const stepSource = linesInStep.join('\n')
      const workingDirectory = stepSource.match(/^\s*working-directory:\s*(.*?)\s*$/m)?.[1]
      const runLineIndexes = linesInStep.flatMap((line, index) =>
        /^\s*run:\s*/.test(line) ? [lineIndexes[index]] : [],
      )
      return {
        source: stepSource,
        shellSource: workflowRunSource(stepSource),
        jobId,
        inScope,
        runLineIndexes,
        workingDirectory: workingDirectory ? yamlScalar(workingDirectory) : defaultWorkingDirectory,
        environment,
      }
    },
  )

  return resolvedSteps.map((step, index) => ({
    ...step,
    writesComposeFileToGithubEnv: resolvedSteps
      .slice(0, index)
      .some(
        previous =>
          previous.jobId === step.jobId && writesComposeFileToGithubEnv(previous.shellSource),
      ),
  }))
}

function workflowRunSource(source) {
  const lines = source.split(/\r?\n/)
  const scripts = []

  for (let index = 0; index < lines.length; index += 1) {
    const run = lines[index].match(/^(\s*)run:\s*(.*?)\s*$/)
    if (!run) continue

    const runIndent = run[1].length
    const body = run[2]
    const scalarBody = yamlScalar(body)
    if (scalarBody && !/^[|>][+-]?$/.test(scalarBody)) {
      scripts.push(scalarBody)
      continue
    }

    for (let next = index + 1; next < lines.length; next += 1) {
      const line = lines[next]
      if (line.trim() && line.match(/^\s*/)[0].length <= runIndent) break
      scripts.push(line.trim())
    }
  }

  return scripts.join('\n')
}

function shellComposeFileAssignmentBefore(source, commandStart) {
  const prefix = shellWords(source.slice(0, commandStart))
  let leadingAssignments = true
  const values = []
  let unresolved = false

  for (const word of prefix) {
    const value = decodeShellWord(word.value).value
    const assignment = value.match(/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/)
    if (leadingAssignments && assignment) {
      if (assignment[1] === 'COMPOSE_FILE') values.push(assignment[2])
      continue
    }

    leadingAssignments = false
    if (assignment?.[1] === 'COMPOSE_FILE' || /^COMPOSE_FILE\b/.test(value)) {
      unresolved = true
    }
  }

  if (values.length === 0 && !unresolved) return undefined
  return {
    value: values.at(-1),
    unresolved: unresolved || values.some(value => /[$`]/.test(value)),
    unsupportedSyntax: unresolved && values.length === 0,
  }
}

function dynamicArgumentMayChangeComposeFile(command, word, assignmentOnly = false) {
  if (!/[$`]/.test(word)) return false

  const assignment = word.match(/^([A-Za-z_][A-Za-z0-9_]*)=/)
  return !(
    assignment &&
    assignment[1] !== 'COMPOSE_FILE' &&
    (assignmentOnly || shellAssignmentBuiltins.has(command))
  )
}

function hasDynamicShellComposeFileMutationArgument(source) {
  const words = shellWords(source).map(word => decodeShellWord(word.value).value)
  let commandPosition = true

  for (let index = 0; index < words.length; index += 1) {
    const word = words[index]
    if (isShellControlOperator(word)) {
      commandPosition = true
      continue
    }
    if (shellCommandPrefixWords.has(word)) {
      commandPosition = true
      continue
    }
    if (!commandPosition) continue
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(word)) continue

    let command = commandWord(word)
    let argumentIndex = index + 1
    while (['builtin', 'command'].includes(command)) {
      let wrappedCommandIndex = argumentIndex
      while (command === 'command' && words[wrappedCommandIndex] === '-p') {
        wrappedCommandIndex += 1
      }
      if (words[wrappedCommandIndex] === '--') wrappedCommandIndex += 1
      if (!words[wrappedCommandIndex]) break
      command = commandWord(words[wrappedCommandIndex])
      argumentIndex = wrappedCommandIndex + 1
    }

    if (shellComposeFileMutationCommands.has(command)) {
      for (let argument = argumentIndex; argument < words.length; argument += 1) {
        if (isShellControlOperator(words[argument])) break
        if (dynamicArgumentMayChangeComposeFile(command, words[argument])) return true
      }
    }
    commandPosition = false
  }
  return false
}

function shellPersistentComposeFileAssignment(
  source,
  conditional = false,
  inheritedExported = false,
) {
  const words = shellWords(source).map(word => decodeShellWord(word.value).value)
  if (words.length === 0) return undefined
  if (hasDynamicShellComposeFileMutationArgument(source)) {
    return { value: undefined, unresolved: true, exported: inheritedExported }
  }

  let firstCommandIndex = 0
  while (
    /^[A-Za-z_][A-Za-z0-9_]*=/.test(words[firstCommandIndex] ?? '') ||
    shellCommandPrefixWords.has(commandWord(words[firstCommandIndex] ?? ''))
  ) {
    firstCommandIndex += 1
  }
  let command = commandWord(words[firstCommandIndex] ?? '')
  let commandArguments = words.slice(firstCommandIndex + 1)
  while (['builtin', 'command'].includes(command)) {
    let wrappedCommandIndex = 0
    while (command === 'command' && commandArguments[wrappedCommandIndex] === '-p') {
      wrappedCommandIndex += 1
    }
    if (commandArguments[wrappedCommandIndex] === '--') wrappedCommandIndex += 1
    if (!commandArguments[wrappedCommandIndex]) break
    command = commandArguments[wrappedCommandIndex]
    commandArguments = commandArguments.slice(wrappedCommandIndex + 1)
  }
  const assignmentOnly = firstCommandIndex === words.length
  if (!assignmentOnly && !shellAssignmentBuiltins.has(command)) {
    const mentionsComposeFile = word => /\bCOMPOSE_FILE\b/.test(word)
    const hasDynamicArgument = commandArguments.some(word =>
      dynamicArgumentMayChangeComposeFile(command, word),
    )
    const printfTargetIndex = commandArguments.indexOf('-v') + 1
    const printfTarget = commandArguments[printfTargetIndex]
    const mutatesComposeFile =
      (['read', 'unset'].includes(command) &&
        commandArguments.some(
          word => word === 'COMPOSE_FILE' || /^COMPOSE_FILE=/.test(word) || /[$`]/.test(word),
        )) ||
      (command === 'printf' &&
        printfTargetIndex > 0 &&
        (mentionsComposeFile(printfTarget ?? '') || /[$`]/.test(printfTarget ?? ''))) ||
      (['let', 'mapfile', 'readarray'].includes(command) &&
        (hasDynamicArgument || commandArguments.some(mentionsComposeFile))) ||
      (['eval', '.', 'source'].includes(command) &&
        (inheritedExported || hasDynamicArgument || commandArguments.some(mentionsComposeFile)))
    if (!mutatesComposeFile) return undefined
    return {
      value: undefined,
      unresolved: true,
      exported: command === 'unset' ? false : inheritedExported,
    }
  }

  const start = assignmentOnly ? 0 : firstCommandIndex + 1
  const values = []
  let unresolved = false
  let exported = assignmentOnly ? inheritedExported : command === 'export'
  for (const word of words.slice(start)) {
    const option = word.match(/^([+-])([A-Za-z]+)$/)
    if (option && !assignmentOnly) {
      if (option[1] === '-' && option[2].includes('x')) exported = true
      if (option[1] === '+' && option[2].includes('x')) {
        exported = false
        unresolved = true
      }
      if (command === 'export' && option[1] === '-' && option[2].includes('n')) {
        exported = false
        unresolved = true
      }
      continue
    }

    const assignment = word.match(/^COMPOSE_FILE=(.*)$/)
    if (assignment) {
      values.push(assignment[1])
      if (!exported) unresolved = true
    } else if (
      word === 'COMPOSE_FILE' ||
      dynamicArgumentMayChangeComposeFile(command, word, assignmentOnly)
    ) {
      unresolved = true
    }
  }
  if (values.length === 0 && !unresolved) return undefined

  return {
    value: values.at(-1),
    unresolved: conditional || unresolved || values.some(value => /[$`]/.test(value)),
    exported: conditional ? undefined : exported,
  }
}

function writesComposeFileToGithubEnv(source) {
  return (
    /\bCOMPOSE_FILE\s*=/.test(source) &&
    /(?:>>?|tee\s+(?:-a\s+)?)\s*["']?(?:\$GITHUB_ENV\b|\$\{GITHUB_ENV\})/.test(source)
  )
}

function shellGithubEnvironmentAssignments(source) {
  const assignments = []

  for (const line of source.split(/\r?\n/)) {
    const redirect = line.match(/\s>>?\s*["']?\$(?:GITHUB_ENV\b|\{GITHUB_ENV\})["']?\s*$/)
    if (!redirect) continue

    const words = shellWords(line.slice(0, redirect.index)).map(
      word => decodeShellWord(word.value).value,
    )
    if (!['echo', 'printf'].includes(commandWord(words[0] ?? ''))) continue

    for (const word of words.slice(1)) {
      const assignment = word.match(/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/)
      if (assignment) assignments.push({ name: assignment[1], value: assignment[2] })
    }
  }

  return assignments
}

function defaultComposePaths(root, workingDirectory) {
  const paths = []
  let directory = workingDirectory
  while (true) {
    for (const name of composeFileNames) paths.push(join(directory, name))
    if (directory === root) break
    const parent = dirname(directory)
    if (parent === directory || relative(root, parent).startsWith('..')) break
    directory = parent
  }
  return paths
}

function assertNoYamlAnchorsOrAliases(source, file) {
  if (hasYamlAnchorsOrAliases(source)) {
    throw new Error(`Cannot statically scan YAML anchors or aliases in ${file}`)
  }
}

function assertComposeFileScannable(source, file) {
  assertNoYamlAnchorsOrAliases(source, file)

  let extendsIndent = -1

  for (const line of source.split(/\r?\n/)) {
    const content = yamlScalar(line)
    if (!content) continue

    const indent = line.match(/^\s*/)[0].length
    if (extendsIndent >= 0 && indent <= extendsIndent) extendsIndent = -1

    const mapping = yamlMappingEntry(line)
    if (mapping?.key === 'include' || yamlInlineMappingValue(line, 'include') !== undefined) {
      throw new Error(`Cannot statically scan Compose include or extends.file in ${file}`)
    }

    const inlineExtends = yamlInlineMappingValue(line, 'extends')
    if (inlineExtends !== undefined && mapping?.key !== 'extends') {
      throw new Error(`Cannot statically scan Compose include or extends.file in ${file}`)
    }

    if (mapping?.key !== 'extends') {
      if (
        extendsIndent >= 0 &&
        indent > extendsIndent &&
        (mapping?.key === 'file' || /(?:^|\s)[*&][\w-]+/.test(content))
      ) {
        throw new Error(`Cannot statically scan Compose include or extends.file in ${file}`)
      }
      continue
    }

    extendsIndent = mapping.indent
    if (
      /^(?:\{|\[)/.test(mapping.value) ||
      /(?:^|[{,])\s*(?:"file"|'file'|file)\s*:/i.test(mapping.value) ||
      /(?:^|\s)[*&][\w-]+/.test(mapping.value)
    ) {
      throw new Error(`Cannot statically scan Compose include or extends.file in ${file}`)
    }
  }
}

function hasYamlAnchorsOrAliases(source) {
  let blockScalarIndent

  for (const line of source.split(/\r?\n/)) {
    const indent = line.match(/^\s*/)[0].length
    if (blockScalarIndent !== undefined) {
      if (!line.trim() || indent > blockScalarIndent) continue
      blockScalarIndent = undefined
    }

    const content = yamlScalar(line)
    if (!content || content.trimStart().startsWith('#')) continue

    const mapping = yamlMappingEntry(line)
    const blockIndicator = mapping?.value ?? content.trim().replace(/^-\s*/, '')
    if (/^[|>][+-]?\d?[+-]?(?:\s+#.*)?$/.test(blockIndicator)) {
      blockScalarIndent = mapping?.indent ?? indent
      continue
    }

    if (/(?:^|[:,\[{]\s*|-\s*)[&*][^\s,\]}]+/.test(content)) return true
  }

  return false
}

function dotenvValue(value, file) {
  const trimmed = value.trim()
  if (trimmed.startsWith("'") || trimmed.startsWith('"')) {
    const quote = trimmed[0]
    const end = trimmed.indexOf(quote, 1)
    if (
      end < 0 ||
      (trimmed.slice(end + 1).trim() &&
        !trimmed
          .slice(end + 1)
          .trimStart()
          .startsWith('#'))
    ) {
      throw new Error(`Cannot statically resolve COMPOSE_FILE in ${file}`)
    }
    return trimmed.slice(1, end)
  }

  return trimmed.replace(/\s+#.*$/, '')
}

function dotenvComposeFile(source, file) {
  let composeFile
  for (const line of source.split(/\r?\n/)) {
    const match = line.match(/^\s*(?:export\s+)?COMPOSE_FILE\s*=\s*(.*?)\s*$/)
    if (match) composeFile = dotenvValue(match[1], file)
  }
  return composeFile
}

function composeFilePaths(value, workingDirectory, pathSeparator, source, file) {
  if (pathSeparator !== undefined && pathSeparator !== ':' && pathSeparator !== '') {
    throw new Error(
      `Cannot statically resolve COMPOSE_FILE path separator "${pathSeparator}" in ${source}`,
    )
  }
  if (typeof value !== 'string' || !isLiteralComposeFileReference(value)) {
    throw new Error(`Cannot statically resolve COMPOSE_FILE "${value}" in ${source}`)
  }

  const references = value.split(':')
  if (references.some(reference => !reference.trim())) {
    throw new Error(`Cannot statically resolve COMPOSE_FILE "${value}" in ${source}`)
  }

  return references.map(reference => ({
    path: resolve(workingDirectory, reference.trim()),
    required: true,
    source: file,
  }))
}

async function readDotenvComposeFile(workingDirectory, source) {
  const dotenvPath = join(workingDirectory, '.env')
  try {
    const dotenv = await readFile(dotenvPath, 'utf8')
    return { value: dotenvComposeFile(dotenv, dotenvPath), path: dotenvPath }
  } catch (error) {
    if (error.code === 'ENOENT') return { value: undefined, path: dotenvPath }
    throw error
  }
}

export async function collectComposeFiles(root, sources, environment = process.env) {
  const references = new Map()

  for (const {
    path,
    source,
    workingDirectory: sourceWorkingDirectory,
    environment: sourceEnvironment,
    writesComposeFileToGithubEnv: sourceWritesComposeFileToGithubEnv,
  } of sources) {
    if (!hasDockerComposeCommand(source)) continue

    const isWorkflow = /[\\/]workflows[\\/][^\\/]+\.ya?ml$/.test(path)
    let commands
    if (isWorkflow) {
      const steps = workflowSteps(source)
      const parsedComposeCommandCount = steps.reduce(
        (count, step) => count + dockerComposeCommandCount(step.source),
        0,
      )
      if (dockerComposeCommandCount(source) !== parsedComposeCommandCount) {
        throw new Error(
          `Cannot parse Docker Compose command in an unparsed workflow step in ${path}`,
        )
      }
      commands = steps.filter(step => step.inScope && hasDockerComposeCommand(step.source))
    } else {
      commands = [
        {
          source,
          shellSource: source,
          workingDirectory: sourceWorkingDirectory,
          environment: sourceEnvironment,
          writesComposeFileToGithubEnv: sourceWritesComposeFileToGithubEnv,
        },
      ]
    }

    for (const command of commands) {
      if (command.workingDirectory && !isLiteralComposeFileReference(command.workingDirectory)) {
        throw new Error(
          `Cannot statically resolve workflow working directory "${command.workingDirectory}" in ${path}`,
        )
      }
      const initialWorkingDirectory = resolve(root, command.workingDirectory || '.')
      const initialComposeFileExported =
        Object.hasOwn(command.environment || {}, 'COMPOSE_FILE') ||
        Object.hasOwn(environment, 'COMPOSE_FILE')
      const invocationSelections = (
        await composeCommandInvocations(
          command.shellSource || command.source,
          initialWorkingDirectory,
          path,
          initialComposeFileExported,
        )
      ).map(({ command: invocation, segment, workingDirectory, shellComposeFile }) => ({
        references: composeFileReferences(invocation.arguments, segment),
        workingDirectory,
        shellComposeFile,
      }))
      if (
        command.writesComposeFileToGithubEnv &&
        invocationSelections.some(selection => selection.references.length === 0)
      ) {
        throw new Error(
          `Cannot statically resolve COMPOSE_FILE written to GITHUB_ENV before Compose step in ${path}`,
        )
      }
      for (const selection of invocationSelections) {
        for (const reference of selection.references) {
          if (!isLiteralComposeFileReference(reference)) {
            throw new Error(
              `Cannot statically resolve explicit Compose file reference "${reference}" in ${path}`,
            )
          }
          references.set(resolve(selection.workingDirectory, reference), {
            required: true,
            source: path,
          })
        }
      }
      if (invocationSelections.some(selection => selection.references.length === 0)) {
        const commandEnvironment = command.environment || {}
        const hasWorkflowComposeFile = Object.hasOwn(commandEnvironment, 'COMPOSE_FILE')
        const hasRunnerComposeFile = Object.hasOwn(environment, 'COMPOSE_FILE')
        const hasComposeFile = hasWorkflowComposeFile || hasRunnerComposeFile
        const composeFile = hasWorkflowComposeFile
          ? commandEnvironment.COMPOSE_FILE
          : environment.COMPOSE_FILE
        const pathSeparator = Object.hasOwn(commandEnvironment, 'COMPOSE_PATH_SEPARATOR')
          ? commandEnvironment.COMPOSE_PATH_SEPARATOR
          : environment.COMPOSE_PATH_SEPARATOR

        for (const selection of invocationSelections.filter(
          candidate => candidate.references.length === 0,
        )) {
          const workingDirectory = selection.workingDirectory
          if (selection.shellComposeFile) {
            if (
              selection.shellComposeFile.unresolved ||
              selection.shellComposeFile.value === undefined
            ) {
              const reason = selection.shellComposeFile.unsupportedSyntax
                ? 'shell COMPOSE_FILE assignment'
                : 'COMPOSE_FILE'
              throw new Error(`Cannot statically resolve ${reason} in ${path}`)
            }
            for (const reference of composeFilePaths(
              selection.shellComposeFile.value,
              workingDirectory,
              pathSeparator,
              path,
              path,
            )) {
              references.set(reference.path, reference)
            }
          } else if (hasWorkflowComposeFile && !composeFile) {
            throw new Error(`Cannot statically resolve COMPOSE_FILE in ${path}`)
          } else if (hasComposeFile) {
            for (const reference of composeFilePaths(
              composeFile,
              workingDirectory,
              pathSeparator,
              path,
              path,
            )) {
              references.set(reference.path, reference)
            }
          } else {
            const dotenv = await readDotenvComposeFile(workingDirectory, path)
            if (dotenv.value) {
              for (const reference of composeFilePaths(
                dotenv.value,
                workingDirectory,
                pathSeparator,
                path,
                dotenv.path,
              )) {
                references.set(reference.path, reference)
              }
            } else {
              for (const defaultPath of defaultComposePaths(root, workingDirectory)) {
                if (!references.has(defaultPath)) {
                  references.set(defaultPath, { required: false, source: path })
                }
              }
            }
          }
        }
      }
    }
  }

  const found = []
  for (const [path, reference] of references) {
    try {
      const source = await readFile(path, 'utf8')
      assertComposeFileScannable(source, path)
      found.push({ path, source })
    } catch (error) {
      if (error.code === 'ENOENT' && !reference.required) continue
      if (error.code === 'ENOENT') {
        throw new Error(
          `Explicit Compose file does not exist: ${path} (referenced by ${reference.source})`,
          { cause: error },
        )
      }
      throw error
    }
  }
  return found
}

function shellLiteralAssignments(source) {
  const words = shellWords(source).map(word => decodeShellWord(word.value).value)
  let index = 0
  while (shellCommandPrefixWords.has(commandWord(words[index] ?? ''))) index += 1
  while (['builtin', 'command'].includes(commandWord(words[index] ?? ''))) {
    const wrapper = commandWord(words[index])
    index += 1
    while (index < words.length && words[index].startsWith('-')) {
      if (wrapper === 'command' && words[index] !== '-p') break
      index += 1
    }
  }
  const command = commandWord(words[index] ?? '')
  if (shellAssignmentBuiltins.has(command)) {
    index += 1
    while (index < words.length && /^[-+][A-Za-z]+$/.test(words[index])) index += 1
    if (words[index] === '--') index += 1
  }

  const assignments = []
  while (index < words.length) {
    const assignment = words[index].match(/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/)
    if (!assignment) break
    assignments.push({ name: assignment[1], value: assignment[2] })
    index += 1
  }
  return index === words.length ? assignments : []
}

function resolveShellAssignmentValue(value, shellVariables) {
  let unresolved = false
  const resolvedValue = value.replace(
    /\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})/g,
    (match, shortName, longName) => {
      const variable = shellVariables.get(shortName ?? longName)
      if (!variable || variable.unresolved || variable.values.size !== 1) {
        unresolved = true
        return match
      }
      return [...variable.values][0]
    },
  )
  return {
    value: resolvedValue,
    unresolved: unresolved || /[$`*?]/.test(resolvedValue),
  }
}

function shellUnresolvedAssignments(source) {
  const words = shellWords(source).map(word => decodeShellWord(word.value).value)
  let index = 0
  while (shellCommandPrefixWords.has(commandWord(words[index] ?? ''))) index += 1
  while (['builtin', 'command'].includes(commandWord(words[index] ?? ''))) {
    const wrapper = commandWord(words[index])
    index += 1
    while (index < words.length && words[index].startsWith('-')) {
      if (wrapper === 'command' && words[index] !== '-p') break
      index += 1
    }
  }
  if (commandWord(words[index] ?? '') !== 'read') return []

  const names = []
  for (const word of words.slice(index + 1)) {
    if (isShellControlOperator(word)) break
    if (word === '--') continue
    if (word.startsWith('-')) continue
    const name = word.match(/^([A-Za-z_][A-Za-z0-9_]*)(?:\[.*\])?$/)?.[1]
    if (name) names.push(name)
  }
  return names
}

function invokedShellScriptPaths(source, file, shellVariables, insideDoubleBracketTest = false) {
  const shellInterpreters = new Set(['bash', 'dash', 'ksh', 'sh', 'zsh'])
  const words = shellWords(source)
  const commandWordStarts = shellCommandWordStarts(source, insideDoubleBracketTest)
  const paths = []

  for (let index = 0; index < words.length; index += 1) {
    if (!commandWordStarts.has(words[index].start)) continue

    const commandValue = decodeShellWord(words[index].value).value
    const variableCommand = commandValue.match(
      /^\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})$/,
    )
    if (variableCommand) {
      const variable = shellVariables.get(variableCommand[1] ?? variableCommand[2])
      if (!variable) {
        throw new Error(`Cannot statically resolve invoked script path in ${file}`)
      }
      if (variable.unresolved || variable.values.size === 0) {
        throw new Error(`Cannot statically resolve invoked script path in ${file}`)
      }
      for (const value of variable.values) {
        if (/[$`*?]/.test(value)) {
          throw new Error(`Cannot statically resolve invoked script path in ${file}`)
        }
        if (value.includes('/') || shellScriptExtensions.has(extname(value))) {
          paths.push({
            path: value,
            commandStart: words[index].start,
            requireShellShebang: !shellScriptExtensions.has(extname(value)),
          })
        }
      }
      continue
    }
    if (
      /[$`*?]/.test(commandValue) &&
      (commandValue.includes('/') ||
        [...shellScriptExtensions].some(extension => commandValue.endsWith(extension)))
    ) {
      throw new Error(`Cannot statically resolve invoked script path in ${file}`)
    }
    const command = commandWord(commandValue).split('/').at(-1)
    let scriptPath
    let requireShellShebang = false
    let interpreterOperand = false
    if (shellInterpreters.has(command)) {
      for (let argument = index + 1; argument < words.length; argument += 1) {
        const raw = rawCommandToken(words[argument].value)
        const value = decodeShellWord(words[argument].value).value
        if (isShellControlOperator(value)) break
        if (raw === '--') {
          scriptPath = words[argument + 1]
            ? decodeShellWord(words[argument + 1].value).value
            : undefined
          interpreterOperand = Boolean(scriptPath && scriptPath !== '-')
          break
        }
        if (raw === '--command' || /^-[a-z]*c/i.test(raw)) {
          const decoded = decodeShellWord(words[argument].value).value
          const commandFlagIndex = raw === '--command' ? -1 : decoded.indexOf('c', 1)
          const attachedCommand = commandFlagIndex >= 0 ? decoded.slice(commandFlagIndex + 1) : ''
          const commandText =
            attachedCommand ||
            (words[argument + 1] ? decodeShellWord(words[argument + 1].value).value : undefined)
          if (commandText) {
            const commandTextWord = attachedCommand ? words[argument] : words[argument + 1]
            paths.push({
              commandText,
              commandStart: words[index].start,
              commandTextStart: commandTextWord.start,
              commandTextEnd: commandTextWord.end,
            })
          }
          break
        }
        if (
          raw === '-o' ||
          raw === '+o' ||
          raw === '-O' ||
          raw === '+O' ||
          raw === '--rcfile' ||
          raw === '--init-file'
        ) {
          argument += 1
          continue
        }
        if (/^--(?:rcfile|init-file)=/.test(raw)) continue
        if (raw.startsWith('-')) {
          if (/^[-+][a-zA-Z]+$/.test(raw) && /[oO]$/.test(raw)) argument += 1
          continue
        }
        scriptPath = value
        interpreterOperand = scriptPath !== '-'
        break
      }
    } else if (command === '.' || command === 'source') {
      scriptPath = words[index + 1] ? decodeShellWord(words[index + 1].value).value : undefined
    } else {
      const value = decodeShellWord(words[index].value).value
      if (value.includes('/') || shellScriptExtensions.has(extname(value))) {
        scriptPath = value
        requireShellShebang = Boolean(extname(value)) && !shellScriptExtensions.has(extname(value))
      }
    }

    if (scriptPath && /[$`*?]/.test(scriptPath)) {
      throw new Error(`Cannot statically resolve invoked script path in ${file}`)
    }
    if (
      scriptPath &&
      (scriptPath.includes('/') ||
        shellScriptExtensions.has(extname(scriptPath)) ||
        interpreterOperand)
    ) {
      paths.push({
        path: scriptPath,
        commandStart: words[index].start,
        requireShellShebang,
      })
    }
  }

  return paths
}

function hasShellScriptShebang(source) {
  const firstLine = source.split(/\r?\n/, 1)[0]
  return /^#!\s*(?:\S*\/)?(?:env(?:\s+-S)?\s+)?(?:bash|dash|ksh|sh|zsh)(?:\s|$)/.test(firstLine)
}

async function repositoryScriptReferences(
  root,
  source,
  initialWorkingDirectory,
  file,
  initialEnvironment = {},
  initialWorkingDirectoryKnown = true,
  initialShellVariables = new Map(),
) {
  const references = []
  let workingDirectory = initialWorkingDirectory
  let workingDirectoryKnown = initialWorkingDirectoryKnown
  let environment = { ...initialEnvironment }
  let composeFileExported = Object.hasOwn(environment, 'COMPOSE_FILE')
  const shellVariables = new Map(initialShellVariables)
  const inheritedShellEnvironment = {
    ...initialEnvironment,
    GITHUB_WORKSPACE: initialEnvironment.GITHUB_WORKSPACE ?? root,
  }
  for (const [name, value] of Object.entries(inheritedShellEnvironment)) {
    if (typeof value !== 'string' || shellVariables.has(name)) continue
    shellVariables.set(name, {
      values: new Set([value]),
      unresolved: /[$`*?]/.test(value),
    })
  }

  for (const segment of shellCommandSegments(source)) {
    if (hasEvaluatedShellSourceCommand(segment.source)) {
      throw new Error('Cannot statically resolve sourced shell command in ' + file)
    }
    const substitutionRanges =
      segment.testExpression || segment.containsDoubleBracketToken
        ? shellSubstitutionRanges(segment.source)
        : []
    for (const range of substitutionRanges) {
      references.push(
        ...(await repositoryScriptReferences(
          root,
          segment.source.slice(range.start, range.end),
          workingDirectory,
          file,
          environment,
          workingDirectoryKnown,
          new Map(shellVariables),
        )),
      )
    }
    const scriptPaths = invokedShellScriptPaths(
      segment.source,
      file,
      shellVariables,
      segment.testExpression && !segment.executionSubstitution,
    )
    for (const script of scriptPaths) {
      if (typeof script.commandText === 'string') {
        const commandEnvironment = { ...environment }
        const inlineComposeFile = shellComposeFileAssignmentBefore(
          segment.source,
          script.commandStart,
        )
        if (inlineComposeFile) {
          commandEnvironment.COMPOSE_FILE = inlineComposeFile.unresolved
            ? undefined
            : inlineComposeFile.value
        }
        references.push(
          ...(await repositoryScriptReferences(
            root,
            script.commandText,
            workingDirectory,
            file,
            commandEnvironment,
            workingDirectoryKnown,
          )),
        )
        continue
      }

      const { path: scriptPath, commandStart, requireShellShebang } = script
      if (!workingDirectoryKnown) {
        throw new Error(`Cannot statically resolve invoked script path in ${file}`)
      }
      const path = resolve(workingDirectory, scriptPath)
      const pathFromRoot = relative(root, path)
      if (
        pathFromRoot === '..' ||
        pathFromRoot.startsWith(`..${sep}`) ||
        isAbsolute(pathFromRoot)
      ) {
        continue
      }
      if (requireShellShebang) {
        let scriptSource
        try {
          scriptSource = await readFile(path, 'utf8')
        } catch (error) {
          if (error.code === 'ENOENT') continue
          throw error
        }
        if (!hasShellScriptShebang(scriptSource)) continue
      }
      const scriptEnvironment = { ...environment }
      const inlineComposeFile = shellComposeFileAssignmentBefore(segment.source, commandStart)
      if (inlineComposeFile) {
        scriptEnvironment.COMPOSE_FILE = inlineComposeFile.unresolved
          ? undefined
          : inlineComposeFile.value
      }
      references.push({ path, workingDirectory, environment: scriptEnvironment })
    }

    const cd = shellDirectoryChange(segment.source)
    if (segment.groupDepth > 0 && cd.kind !== 'none') {
      workingDirectoryKnown = false
      continue
    }
    if (segment.conditional && cd.kind !== 'none') {
      workingDirectoryKnown = false
    } else if (cd.kind === 'unknown') {
      workingDirectoryKnown = false
    } else if (cd.kind === 'target') {
      if (
        segment.separatorBefore === '||' ||
        segment.separatorBefore === '&&' ||
        segment.separatorAfter === '||' ||
        segment.separatorAfter === '&&' ||
        segment.separatorBefore === '|' ||
        segment.separatorBefore === '&' ||
        segment.separatorAfter === '|' ||
        segment.separatorAfter === '&'
      ) {
        workingDirectoryKnown = false
      } else {
        const nextWorkingDirectory = resolve(workingDirectory, cd.target)
        try {
          if (!(await stat(nextWorkingDirectory)).isDirectory()) {
            workingDirectoryKnown = false
          } else {
            workingDirectory = nextWorkingDirectory
          }
        } catch {
          workingDirectoryKnown = false
        }
      }
    }

    const persistentComposeFile = shellPersistentComposeFileAssignment(
      segment.source,
      segment.conditional,
      composeFileExported,
    )
    if (persistentComposeFile) {
      if (
        persistentComposeFile.unresolved ||
        persistentComposeFile.exported !== true ||
        persistentComposeFile.value === undefined
      ) {
        environment.COMPOSE_FILE = undefined
      } else {
        environment.COMPOSE_FILE = persistentComposeFile.value
      }
      if (persistentComposeFile.exported !== undefined) {
        composeFileExported = persistentComposeFile.exported
      }
    }

    if (hasShellSourceCommand(segment.source)) {
      environment.COMPOSE_FILE = undefined
      composeFileExported = true
      workingDirectoryKnown = false
    }

    for (const assignment of shellLiteralAssignments(segment.source)) {
      const { value, unresolved } = resolveShellAssignmentValue(assignment.value, shellVariables)
      const previous = shellVariables.get(assignment.name)
      if (segment.conditional && previous) {
        previous.values.add(value)
        previous.unresolved ||= unresolved
      } else {
        shellVariables.set(assignment.name, {
          values: new Set([value]),
          unresolved,
        })
      }
    }

    for (const name of shellUnresolvedAssignments(segment.source)) {
      shellVariables.set(name, { values: new Set(), unresolved: true })
    }
  }

  return references
}

async function directlyInvokedWorkflowScripts(root, workflows, environment = process.env) {
  const found = []
  const pending = []

  for (const workflow of workflows) {
    const githubEnvironmentByJob = new Map()
    for (const step of workflowSteps(workflow.source)) {
      if (!step.inScope) continue
      const jobKey = step.jobId ?? ''
      const githubEnvironment = githubEnvironmentByJob.get(jobKey) ?? {}
      const workingDirectory = resolve(root, step.workingDirectory || '.')
      const stepEnvironment = {
        ...environment,
        GITHUB_WORKSPACE: environment.GITHUB_WORKSPACE ?? root,
        RUNNER_TEMP: environment.RUNNER_TEMP ?? resolve(root, '..', '.multica-runner-temp'),
        ...githubEnvironment,
        ...step.environment,
      }
      const shellVariables = new Map(
        Object.entries(stepEnvironment).map(([name, value]) => [
          name,
          {
            values: new Set([value]),
            unresolved: typeof value !== 'string' || /[$`*?]/.test(value),
          },
        ]),
      )
      const references = await repositoryScriptReferences(
        root,
        step.shellSource,
        workingDirectory,
        workflow.path,
        stepEnvironment,
        true,
        shellVariables,
      )
      pending.push(
        ...references.map(reference => ({
          ...reference,
          writesComposeFileToGithubEnv: step.writesComposeFileToGithubEnv,
        })),
      )

      const updatedGithubEnvironment = { ...githubEnvironment }
      for (const assignment of shellGithubEnvironmentAssignments(step.shellSource)) {
        const { value, unresolved } = resolveShellAssignmentValue(assignment.value, shellVariables)
        updatedGithubEnvironment[assignment.name] = value
        shellVariables.set(assignment.name, {
          values: new Set([value]),
          unresolved,
        })
      }
      githubEnvironmentByJob.set(jobKey, updatedGithubEnvironment)
    }
  }

  const visited = new Set()
  while (pending.length > 0) {
    const script = pending.shift()
    const environmentKey = JSON.stringify(
      Object.entries(script.environment).sort(([left], [right]) => left.localeCompare(right)),
    )
    const key = `${script.path}\0${script.workingDirectory}\0${environmentKey}\0${script.writesComposeFileToGithubEnv}`
    if (visited.has(key)) continue
    visited.add(key)

    let source
    try {
      source = await readFile(script.path, 'utf8')
    } catch (error) {
      if (error.code === 'ENOENT') continue
      throw error
    }

    const writesComposeFile =
      script.writesComposeFileToGithubEnv || writesComposeFileToGithubEnv(source)
    found.push({ ...script, source, writesComposeFileToGithubEnv: writesComposeFile })

    const references = await repositoryScriptReferences(
      root,
      source,
      script.workingDirectory,
      script.path,
      script.environment,
    )
    pending.push(
      ...references.map(reference => ({
        ...reference,
        writesComposeFileToGithubEnv: writesComposeFile,
      })),
    )
  }

  return found
}

async function main() {
  const root = process.cwd()
  const workflowFiles = await listTextFiles(join(root, '.github', 'workflows'))
  if (!workflowFiles.some(path => /\.ya?ml$/i.test(path))) {
    throw new Error(`No workflow files found in ${join(root, '.github', 'workflows')}`)
  }
  const githubFiles = await listTextFiles(join(root, '.github'))
  const giteaFiles = await listTextFiles(join(root, '.gitea'))
  const configFiles = [...githubFiles, ...giteaFiles].filter(path => !/\.test\.[^.]+$/.test(path))
  const sources = await Promise.all(
    configFiles.map(async path => ({ path, source: await readFile(path, 'utf8') })),
  )
  const scopedWorkflows = sources.filter(
    ({ path, source }) =>
      /[\\/](?:workflows)[\\/][^\\/]+\.ya?ml$/.test(path) && isInScopeWorkflow(source),
  )
  const helperSources = sources.filter(
    ({ path }) =>
      path !== fileURLToPath(import.meta.url) && /[\\/](?:actions|scripts)[\\/]/.test(path),
  )
  const workflowScriptSources = await directlyInvokedWorkflowScripts(
    root,
    scopedWorkflows,
    process.env,
  )
  const invokedScriptPaths = new Set(workflowScriptSources.map(({ path }) => path))
  const scannedSources = [
    ...scopedWorkflows,
    ...helperSources.filter(({ path }) => !invokedScriptPaths.has(path)),
    ...workflowScriptSources,
  ]
  const composeFiles = await collectComposeFiles(root, scannedSources)
  const scanned = new Map([...scannedSources, ...composeFiles].map(item => [item.path, item]))
  if (scanned.size === 0) throw new Error('No Docker workflow or helper files were scanned')
  const violations = [...scanned.values()].flatMap(({ path, source }) =>
    findDockerSafetyViolations(source, relative(root, path)),
  )

  if (violations.length > 0) {
    for (const violation of violations) {
      console.error(`${violation.file}:${violation.line}: ${violation.message}`)
    }
    process.exitCode = 1
    return
  }

  console.log(`Docker workflow safety passed (${scanned.size} files checked)`)
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) await main()
