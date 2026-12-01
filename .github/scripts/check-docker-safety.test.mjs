import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { chmod, mkdtemp, mkdir, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { collectComposeFiles, findDockerSafetyViolations } from './check-docker-safety.mjs'

const scriptPath = fileURLToPath(new URL('./check-docker-safety.mjs', import.meta.url))

test('rejects fixed Docker host ports and fixed compose ports', () => {
  const fixedPort = [5432, 5432].join(':')
  const name = '"rari-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}-${GITHUB_JOB}"'
  const workflow = `docker run --name ${name} --publish=127.0.0.1:${fixedPort} postgres`
  const compose = `services:\n  db:\n    ports:\n      - ${JSON.stringify(fixedPort)}`

  assert.deepEqual(
    findDockerSafetyViolations(workflow).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(`docker run --name ${name} -p ${fixedPort} postgres`).map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(`docker run --name ${name} -dp ${fixedPort} postgres`).map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(`docker run --name ${name} -it -p ${fixedPort} postgres`).map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      'docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" --publish "127.0.0.1:5432:5432" postgres',
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(compose).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker compose run --publish 5432:5432 db').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker compose -p ci run --publish 5432:5432 db').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('services:\n  db:\n    ports:\n      - 5432:5432').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('services:\n  db:\n    ports:\n    - "5432:5432"').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      ['services:', '  db:', '    ports:', '      - published: 5432', '        target: 5432'].join(
        '\n',
      ),
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('services:\n  db:\n    ports:\n      - target: 5432').map(
      ({ message }) => message,
    ),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'services:',
        '  db:',
        "    'ports':",
        "      - 'published': 5432",
        "        'target': 5432",
      ].join('\n'),
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      "services: {db: {'ports': [{'published': 5432, 'target': 5432}]}}",
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
})

test('rejects literal host ports when the container port is variable', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const docker = `docker run ${name} -p 5432:$PG_PORT postgres`
  const dockerSpecialParameter = `docker run ${name} -p "5432:$?" postgres`
  const composeScalar = 'services:\n  db:\n    ports:\n      - "5432:${PG_PORT}"'
  const composeFlow = 'services:\n  db:\n    ports: ["5432:${PG_PORT}"]'

  for (const source of [docker, dockerSpecialParameter, composeScalar, composeFlow]) {
    assert.deepEqual(
      findDockerSafetyViolations(source).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('rejects variable host ports in Docker publish flags', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `docker run ${name} -p "$HOST_PORT:5432" postgres`,
    `docker run ${name} --publish "$HOST_PORT:5432" postgres`,
    `docker run ${name} --publish="$HOST_PORT:5432" postgres`,
    `docker run ${name} -dp "\${DB_PORT}:5432" postgres`,
  ]

  for (const command of commands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }

  assert.deepEqual(
    findDockerSafetyViolations(`docker run ${name} -p "\${HOST_PORT:+}:5432" postgres`).map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
})

test('rejects Docker publish words that shell quoting or xargs can rewrite', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `docker run ${name} -p $'5432':5432 postgres`,
    `docker run ${name} -p "54"32:5432 postgres`,
    `docker run ${name} -p 5432':5432' postgres`,
    `xargs -I{} docker run ${name} -p {}:5432 postgres`,
    `docker run ${name} -\\p 5432:5432 image`,
    `docker run ${name} -'p' 5432:5432 image`,
    `docker run ${name} -\${PUBLISH_FLAG} 5432:5432 image`,
    `docker run ${name} -"\${PUBLISH_FLAG}" 5432:5432 image`,
    `docker run ${name} --publish\${EMPTY} 5432:5432 image`,
  ]

  for (const command of commands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('rejects shell substitutions in fixed Docker host-port mappings', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `docker run ${name} -p "$(printf 5432):5432" postgres`,
    'docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" --publish "`printf 5432`:5432" postgres',
    `docker run ${name} -p "5432:$(printf 5432)" postgres`,
    `docker run ${name} -p {5432..5432}:5432 postgres`,
    `docker run ${name} -p 5432:{5432..5432} postgres`,
  ]

  for (const command of commands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('rejects variable values in Compose host-port positions', () => {
  const sources = [
    'services:\n  db:\n    ports:\n      - "$HOST_PORT:5432"',
    'services:\n  db:\n    ports:\n      - "${DB_PORT}:5432"',
    'services:\n  db:\n    ports:\n      - target: 5432\n        published: ${DB_PORT}',
  ]

  for (const source of sources) {
    assert.deepEqual(
      findDockerSafetyViolations(source).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }

  assert.deepEqual(
    findDockerSafetyViolations('services:\n  db:\n    ports:\n      - "${HOST_PORT:+}:5432"'),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      'services:\n  db:\n    ports:\n      - target: 5432\n        published: ${HOST_PORT:+}',
    ),
    [],
  )
})

test('rejects global Docker cleanup and filters that are not unique to a job', () => {
  assert.deepEqual(
    findDockerSafetyViolations(['docker', 'system', 'prune', '-af'].join(' ')).map(
      ({ message }) => message,
    ),
    ['Docker system prune is not allowed'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker buildx prune -af').map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker buildx --builder ci prune -af').map(
      ({ message }) => message,
    ),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker --context remote system prune -af').map(
      ({ message }) => message,
    ),
    ['Docker system prune is not allowed'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      ['docker', 'network', 'prune', '--filter', 'label=ci.task=$GITHUB_RUN_ID'].join(' '),
    ).map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'docker',
        'network',
        'prune',
        '--filter',
        '"label=ci.task=$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB-${{ toJSON(matrix) }}"',
      ].join(' '),
    ),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker system prune --filter "label=ci.task=$TASK_ID"').map(
      ({ message }) => message,
    ),
    ['Docker system prune is not allowed'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'jobs:',
        '  check:',
        '    strategy:',
        '      matrix:',
        '        os: [linux, windows]',
        '        target: [x86, arm]',
        '    steps:',
        '      - run: docker network prune --filter "label=ci.task=${{ github.run_id }}-${{ github.run_attempt }}-${{ github.job }}-${{ matrix.target }}"',
      ].join('\n'),
      '.github/workflows/check.yml',
    ).map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'jobs:',
        '  check:',
        '    strategy:',
        '      matrix:',
        '        os: [linux, windows]',
        '        target: [x86, arm]',
        '    steps:',
        '      - run: docker network prune --filter "label=ci.task=${{ github.run_id }}-${{ github.run_attempt }}-${{ github.job }}-${{ matrix.os }}-${{ matrix.target }}"',
      ].join('\n'),
      '.github/workflows/check.yml',
    ),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'jobs:',
        '  check:',
        '    strategy:',
        '      matrix:',
        '        os: [linux, windows]',
        '        target: [x86]',
        '        include:',
        '          - os: linux',
        '            target: x86',
        '            variant: first',
        '          - os: linux',
        '            target: x86',
        '            variant: second',
        '    steps:',
        '      - run: docker network prune --filter "label=ci.task=${{ github.run_id }}-${{ github.run_attempt }}-${{ github.job }}-${{ matrix.os }}-${{ matrix.target }}"',
      ].join('\n'),
      '.github/workflows/check.yml',
    ).map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'jobs:',
        '  check:',
        '    strategy:',
        '      matrix:',
        '        os: [linux, windows]',
        '        target: [x86]',
        '        include:',
        '          - os: linux',
        '            target: x86',
        '            variant: first',
        '          - os: linux',
        '            target: x86',
        '            variant: second',
        '    steps:',
        '      - run: docker network prune --filter "label=ci.task=${{ github.run_id }}-${{ github.run_attempt }}-${{ github.job }}-${{ matrix.os }}-${{ matrix.target }}-${{ matrix.variant }}"',
      ].join('\n'),
      '.github/workflows/check.yml',
    ),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      'docker network prune --filter "label=ci.task=${{ github.run_id }}-${{ github.run_attempt }}-${{ github.job }}"',
    ).map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      ['docker', 'network', 'prune', '--filter', 'label=ci.task=$TASK_ID'].join(' '),
    ),
    [],
  )
  const listContainers = ['docker', 'ps', '-aq'].join(' ')
  assert.deepEqual(
    findDockerSafetyViolations(['docker', 'rm', '-f', `$(${listContainers})`].join(' ')).map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
})

test('normalizes quoted fragments in Docker command, group, and subcommand words', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const publishCommands = [
    `"docker" run ${name} -p 5432:5432 image`,
    `do"cker" run ${name} -p 5432:5432 image`,
    `docker "ru"n ${name} -p 5432:5432 image`,
  ]

  for (const command of publishCommands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }

  assert.deepEqual(
    findDockerSafetyViolations('docker "sys"tem prune -af').map(({ message }) => message),
    ['Docker system prune is not allowed'],
  )
})

test('matches container names relative to each Docker invocation', () => {
  const scopedName = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  assert.deepEqual(
    findDockerSafetyViolations(`${scopedName}; docker run --name fixed alpine`).map(
      ({ message }) => message,
    ),
    ['container name is not unique to this job'],
  )
})

test('recognizes Docker commands immediately after shell control operators', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const cases = [
    [`echo ready;docker run ${name} -p 5432:5432 image`, 'fixed host-port publishing'],
    ['echo ready &&docker system prune -af', 'Docker system prune is not allowed'],
  ]

  for (const [command, message] of cases) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      [message],
    )
  }
})

test('scans Docker commands inside quoted shell scripts', () => {
  const name = 'rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB'
  const publishCommands = [
    `bash -c "docker run --name ${name} -p 5432:5432 image"`,
    `sh -c 'docker run --name ${name} -p 5432:5432 image'`,
    `bash -c $'docker run --name ${name} -p 5432:5432 image'`,
    `bash -c $'\\x64ocker run --name ${name} -p 5432:5432 image'`,
    `bash -c $'do'cker\\ run\\ --name\\ ${name}\\ -p\\ 5432:5432\\ image`,
  ]

  for (const command of publishCommands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }

  assert.deepEqual(
    findDockerSafetyViolations("sh -c 'docker rm -f $(docker ps -aq)'").map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
})

test('scans Docker commands inside process substitutions', () => {
  const name = 'rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB'
  for (const command of [
    `cat <(docker run --name ${name} -p 5432:5432 image)`,
    `tee >(docker run --name ${name} -p 5432:5432 image)`,
  ]) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('scans Docker commands passed to env split-string', () => {
  assert.ok(
    findDockerSafetyViolations("env -S 'docker run -p 5432:5432 img'").some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('scans Docker commands stored in quoted shell assignments', () => {
  const name = 'rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB'
  const commands = [
    `CMD="docker run --name ${name} -p 5432:5432 image"; $CMD`,
    `CMD='docker run --name ${name} -p 5432:5432 image'; eval "$CMD"`,
  ]

  for (const command of commands) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('resolves literal Docker executable assignments', () => {
  const name = '"rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  for (const command of [
    `D=docker; $D run --name ${name} -p 5432:5432 image`,
    `D=docker; echo D=echo; $D run --name ${name} -p 5432:5432 image`,
  ]) {
    assert.deepEqual(
      findDockerSafetyViolations(command).map(({ message }) => message),
      ['fixed host-port publishing'],
    )
  }
})

test('checks Docker publish flags expanded from argument variables', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `OPTS='-p 5432:5432'; docker run ${name} $OPTS image`,
    `OPTS='-p 5432:5432'; docker run ${name} \${OPTS} image`,
    `docker run ${name} \${OPTS} image`,
    `docker run ${name} "$@" image`,
    `OPTS='-p 5432:5432'; docker create ${name} $OPTS image`,
    "OPTS='--publish published=5432,target=80'; docker service create --replicas 2 $OPTS image",
  ]

  for (const command of commands) {
    assert.ok(
      findDockerSafetyViolations(command).some(
        ({ message }) => message === 'fixed host-port publishing',
      ),
      command,
    )
  }

  assert.doesNotThrow(() =>
    findDockerSafetyViolations(`OPTS='--network host'; docker run ${name} $OPTS image`),
  )
})

test('fails closed when a Bash array expansion is consumed by a short Docker option', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const command = `VOLS=(x -p 5432:5432); docker run ${name} -v "\${VOLS[@]}" img`

  assert.ok(
    findDockerSafetyViolations(command).some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('fails closed when positional arguments are consumed by a short Docker option', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'

  assert.ok(
    findDockerSafetyViolations(`docker run ${name} -e "$@" img`).some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('fails closed on an array expansion with an operator suffix in a short option', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'

  assert.ok(
    findDockerSafetyViolations(
      `VOLS=(x -p 5432:5432); docker run ${name} -v "\${VOLS[@]:0}" img`,
    ).some(({ message }) => message === 'fixed host-port publishing'),
  )
})

test('fails closed on an array expansion with an operator suffix in an attached option', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'

  assert.ok(
    findDockerSafetyViolations(
      `VOLS=(x -p 5432:5432); docker run ${name} --volume="\${VOLS[@]:0}" img`,
    ).some(({ message }) => message === 'fixed host-port publishing'),
  )
})

test('fails closed on a sliced positional-parameter expansion in a short option', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'

  for (const expansion of ['${@:2}', '${*:2}']) {
    assert.ok(
      findDockerSafetyViolations(`docker run ${name} -e "${expansion}" img`).some(
        ({ message }) => message === 'fixed host-port publishing',
      ),
      expansion,
    )
  }
})

test('fails closed on indirect Bash array expansions in Docker options', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `VOLS=(x -p 5432:5432); docker run ${name} -v "\${!VOLS[@]}" img`,
    `VOLS=(x -p 5432:5432); docker run ${name} --volume="\${!VOLS[*]}" img`,
  ]

  for (const command of commands) {
    assert.ok(
      findDockerSafetyViolations(command).some(
        ({ message }) => message === 'fixed host-port publishing',
      ),
      command,
    )
  }
})

test('fails closed on an indirect array reference in short and attached Docker options', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const commands = [
    `ref='VOLS[@]'; VOLS=(x -p 5432:5432); docker run ${name} -v "\${!ref}" img`,
    `ref='VOLS[@]'; VOLS=(x -p 5432:5432); docker run ${name} --volume="\${!ref}" img`,
  ]

  for (const command of commands) {
    assert.ok(
      findDockerSafetyViolations(command).some(
        ({ message }) => message === 'fixed host-port publishing',
      ),
      command,
    )
  }
})

test('checks unquoted variable expansion embedded in Docker option values', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const command = `OPTS='ci=1 -p 5432:5432'; docker run ${name} --label=$OPTS image`
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      OPTS: "ci=1 -p 5432:5432"',
    '    steps:',
    '      - run: |',
    `          docker run ${name} --label $OPTS image`,
  ].join('\n')

  assert.deepEqual(
    findDockerSafetyViolations(command).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(workflow, '.github/workflows/check.yml').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
  assert.doesNotThrow(() =>
    findDockerSafetyViolations(
      `OPTS='ci=1 -p 5432:5432'; docker run ${name} --label="$OPTS" image`,
    ),
  )
  assert.ok(
    findDockerSafetyViolations(`docker run ${name} --label=$UNRESOLVED image`).some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('keeps command substitution assignments scoped to their shell', () => {
  assert.deepEqual(
    findDockerSafetyViolations(
      'D=docker; result=$(D=echo; printf ok); "$D" run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" -p 5432:5432 image',
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
})

test('resolves Docker executable assignments in parenthesized subshells', () => {
  assert.deepEqual(
    findDockerSafetyViolations(
      '( D=docker; "$D" run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" -p 5432:5432 image )',
    ).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
})

test('ignores parentheses in shell comments when scoping assignments', () => {
  const command = [
    'D=docker; (',
    '  # ) is comment text, not the end of the subshell',
    '  D=echo; printf ok',
    '); "$D" run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" -p 5432:5432 image',
  ].join('\n')

  assert.deepEqual(
    findDockerSafetyViolations(command).map(({ message }) => message),
    ['fixed host-port publishing'],
  )
})

test('fails closed on dynamic executable assignments', () => {
  assert.throws(
    () => findDockerSafetyViolations('D="$(printf docker)"; "$D" run -p 5432:5432 image'),
    /Cannot statically resolve shell command variable D/,
  )
  assert.throws(
    () => findDockerSafetyViolations('result=$(D="$(printf docker)"; "$D" run -p 5432:5432 image)'),
    /Cannot statically resolve shell command variable D/,
  )
  assert.doesNotThrow(() => findDockerSafetyViolations('D="$(printf docker)"; echo "$D"'))
})

test('fails closed on unresolved command-position shell expansions', () => {
  const commands = [
    '"${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    '"$(which docker)" run -p 5432:5432 img',
    '$(which docker) run -p 5432:5432 img',
    'for D in docker; do "$D" run -p 5432:5432 img; done',
    'read D <<< docker; $D run -p 5432:5432 img',
    'exec "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'env "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'env -u IF "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'command "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'sudo "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'sudo -u IF "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'sudo -Hu deploy "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'timeout 60 "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'nohup "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'xargs -I{} "${DOCKER_BIN:-docker}" run -p 5432:5432 img',
    'timeout 60 "${DOCKER_BIN:-docker}" run --publish=5432:5432 img',
    'xargs -I{} "${DOCKER_BIN:-docker}" run -dp 5432:5432 img',
    'timeout 60 "${DOCKER_BIN:-docker}" container run -p 5432:5432 alpine',
    'timeout 60 "${DOCKER_BIN:-docker}" container prune -f',
    'timeout 60 "${DOCKER_BIN:-docker}" service create --publish published=5432,target=80 image',
    'timeout 60 "${DOCKER_BIN:-docker}" system prune -af',
    'bash -c \'"${DOCKER_BIN:-docker}" run -p 5432:5432 img\'',
    'bash -c\'"${DOCKER_BIN:-docker}" run -p 5432:5432 img\'',
    'sh -c \'"${DOCKER_BIN:-docker}" run -p 5432:5432 img\'',
    'bash -o pipefail -c \'"${DOCKER_BIN:-docker}" run -p 5432:5432 img\'',
    'bash -O extglob -c \'"${DOCKER_BIN:-docker}" run -p 5432:5432 img\'',
  ]

  for (const command of commands) {
    assert.throws(
      () => findDockerSafetyViolations(command),
      /Cannot statically resolve shell command/,
      command,
    )
  }
})

test('allows a wrapped Docker container prune only with a job-scoped label filter', () => {
  assert.doesNotThrow(() =>
    findDockerSafetyViolations(
      'timeout 60 "${DOCKER_BIN:-docker}" container prune --filter "label=ci.task=$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB-${{ toJSON(matrix) }}"',
    ),
  )
})

test('does not borrow a later Docker prune filter across shell operators', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    runs-on: ubuntu-latest',
    '    steps:',
    '      - run: |',
    '          timeout 60 "${DOCKER_BIN:-docker}" container prune -f && docker container prune --filter "label=ci.task=$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"',
  ].join('\n')

  assert.throws(
    () => findDockerSafetyViolations(workflow, '.github/workflows/guard.yml'),
    /Cannot statically resolve shell command/,
  )
})

test('does not treat package-manager build arguments as unresolved Docker commands', () => {
  assert.doesNotThrow(() =>
    findDockerSafetyViolations('pnpm --filter "${{ steps.pkg.outputs.name }}" build'),
  )
})

test('resolves Docker executable assignments across a workflow run block', () => {
  const name = '"rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const workflow = `jobs:\n  check:\n    steps:\n      - run: |\n          D=docker\n          $D run --name ${name} -p 5432:5432 image`

  assert.deepEqual(
    findDockerSafetyViolations(workflow, '.github/workflows/assigned-docker.yml').map(
      ({ message }) => message,
    ),
    ['fixed host-port publishing'],
  )
})

test('does not trust a safe container name assignment from another workflow step', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      NAME: "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB -p 5432:5432"',
    '    steps:',
    '      - run: |',
    '          NAME="rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"',
    '      - run: docker run --name $NAME alpine',
  ].join('\n')

  assert.ok(
    findDockerSafetyViolations(workflow, '.github/workflows/cross-step-name.yml').some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('does not trust a safe container name assignment after the Docker invocation', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      NAME: "safe -p 5432:5432"',
    '    steps:',
    '      - run: |',
    '          docker run --name $NAME alpine',
    '          NAME="rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"',
  ].join('\n')

  assert.ok(
    findDockerSafetyViolations(workflow, '.github/workflows/late-name-assignment.yml').some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )
})

test('does not trust a safe container name assignment from a completed subshell', () => {
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      NAME: "safe -p 5432:5432"',
    '    steps:',
    '      - run: |',
    '          (',
    '            NAME="rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"',
    '          )',
    '          docker run --name $NAME alpine',
  ].join('\n')

  assert.ok(
    findDockerSafetyViolations(workflow, '.github/workflows/subshell-name-assignment.yml').some(
      ({ message }) => message === 'fixed host-port publishing',
    ),
  )

  const scopedWorkflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      NAME: "safe -p 5432:5432"',
    '    steps:',
    '      - run: |',
    '          (',
    '            NAME="rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"',
    '            docker run --name $NAME alpine',
    '          )',
  ].join('\n')

  assert.deepEqual(
    findDockerSafetyViolations(scopedWorkflow, '.github/workflows/scoped-name-assignment.yml'),
    [],
  )
})

test('requires Docker container names to include the run, attempt, and job identity', () => {
  assert.deepEqual(
    findDockerSafetyViolations('docker create --name rari-smoke-image alpine').map(
      ({ message }) => message,
    ),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker --context remote run --name fixed alpine').map(
      ({ message }) => message,
    ),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_JOB" alpine').map(
      ({ message }) => message,
    ),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      'docker run --name "rari-\\$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" alpine',
    ).map(({ message }) => message),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      "docker create --name 'rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB' alpine",
    ).map(({ message }) => message),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        "smoke_container='rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB'",
        'docker create --name "$smoke_container" alpine',
      ].join('\n'),
    ).map(({ message }) => message),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      [
        'smoke_container="rari-smoke-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}-${GITHUB_JOB}"',
        'docker create --name "$smoke_container" alpine',
      ].join('\n'),
    ),
    [],
  )
  const matrixWorkflow = dimensions =>
    [
      'jobs:',
      '  check:',
      '    strategy:',
      '      matrix:',
      '        os: [linux, windows]',
      '        target: [x86, arm]',
      '    steps:',
      `      - run: docker create --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB-${dimensions}" alpine`,
    ].join('\n')
  assert.deepEqual(
    findDockerSafetyViolations(
      matrixWorkflow('${{ matrix.target }}'),
      '.github/workflows/check.yml',
    ).map(({ message }) => message),
    ['container name is not unique to this job'],
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      matrixWorkflow('${{ matrix.os }}-${{ matrix.target }}'),
      '.github/workflows/check.yml',
    ),
    [],
  )
})

test('does not reuse container name assignments from another workflow job', () => {
  const workflow = [
    'jobs:',
    '  first:',
    '    steps:',
    '      - run: |',
    '          c="rari-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}-${GITHUB_JOB}"',
    '          docker create --name "$c" alpine',
    '  second:',
    '    steps:',
    '      - run: |',
    '          c=fixed',
    '          docker create --name "$c" alpine',
  ].join('\n')
  const violations = findDockerSafetyViolations(workflow, '.github/workflows/check.yml')

  assert.ok(
    violations.some(
      violation =>
        violation.line === 11 && violation.message === 'container name is not unique to this job',
    ),
  )
})

test('resolves explicit Compose files from commented steps in the step working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-'))
  const subdirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps: # run steps',
    '      - name: Start services',
    '        working-directory: services/api',
    '        run: docker compose -f custom-compose.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(subdirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom-compose.yml'), 'services: {}\n')
    await writeFile(join(subdirectory, 'custom-compose.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'services/api/custom-compose.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('resolves Compose files from the shell working directory after cd', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-cd-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          cd services/api',
    '          docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(join(serviceDirectory, 'compose.yaml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.ok(composeFiles.some(({ path }) => path === join(serviceDirectory, 'compose.yaml')))
    assert.ok(
      composeFiles.some(
        ({ path, source }) =>
          path === join(serviceDirectory, 'compose.yaml') &&
          findDockerSafetyViolations(source, path).some(
            ({ message }) => message === 'fixed host-port publishing',
          ),
      ),
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when conditional directory changes may affect Compose working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-conditional-cd-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const scripts = [
    ['if [ "$MODE" = test ]', 'then', '  cd services/api', 'fi', 'docker compose up'],
    ['case "$MODE" in', '  test)', '    cd services/api', '    ;;', 'esac', 'docker compose up'],
  ]

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )
    await writeFile(join(serviceDirectory, 'compose.yaml'), 'services: {}\n')

    for (const script of scripts) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        ...script.map(line => `          ${line}`),
      ].join('\n')

      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
        /Cannot statically resolve shell working directory/,
        script.join('\n'),
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a function directory change may affect Compose working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-function-cd-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const functionHeaders = [
    'use_service_directory() {',
    'use_service_directory () {',
    'function use_service_directory {',
  ]

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )
    await writeFile(join(serviceDirectory, 'compose.yaml'), 'services: {}\n')

    for (const functionHeader of functionHeaders) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        `          ${functionHeader}`,
        '            cd services/api',
        '          }',
        '          if [ "$MODE" = test ]; then',
        '            use_service_directory',
        '          fi',
        '          docker compose up',
      ].join('\n')

      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
        /Cannot statically resolve shell working directory/,
        functionHeader,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('keeps function scope open when a brace is an echo argument', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-function-brace-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          f() { echo }; cd services/api; }',
    '          docker compose up',
  ].join('\n')

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )
    await writeFile(join(serviceDirectory, 'compose.yaml'), 'services: {}\n')

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
      /Cannot statically resolve shell working directory/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('does not count an echo brace argument as a nested function block', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-function-open-brace-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          f() { echo {; }',
    '          cd services/api',
    '          docker compose up',
  ].join('\n')

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )
    await writeFile(join(serviceDirectory, 'compose.yaml'), 'services: {}\n')

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.ok(
      composeFiles.some(({ path }) => path === join(serviceDirectory, 'compose.yaml')),
      'the Compose invocation still resolves after the function body closes',
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a Compose working directory cannot be resolved after cd', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-cd-dynamic-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const dynamicWorkflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          cd "$SERVICE_DIRECTORY"',
    '          docker compose up',
  ].join('\n')
  const conditionalWorkflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          false && cd services/api',
    '          docker compose -f custom.yml up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    for (const workflow of [dynamicWorkflow, conditionalWorkflow]) {
      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
        /Cannot statically resolve shell working directory/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when pushd or popd changes the Compose working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-pushd-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(serviceDirectory, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    const directoryScripts = [
      ['pushd services/api'],
      ['popd'],
      ['if true; then pushd services/api; fi'],
      ['case "$MODE" in', 'test', ') pushd services/api ;;', 'esac'],
      ['( pushd services/api; docker compose up )'],
      ['(pushd services/api; case "$MODE" in test) docker compose up ;; esac)'],
    ]
    for (const directoryScript of directoryScripts) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        ...directoryScript.map(line => `          ${line}`),
        '          docker compose up',
      ].join('\n')

      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
        /Cannot statically resolve shell working directory/,
        directoryScript.join('\n'),
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('keeps parenthesized directory changes scoped away from other Compose commands', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-subshell-cd-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const scripts = [
    ['docker compose up; (cd services/api; ./cleanup.sh)'],
    ['(cd services/api; ./cleanup.sh); docker compose up'],
  ]

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(serviceDirectory, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    for (const script of scripts) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        ...script.map(line => `          ${line}`),
      ].join('\n')
      const composeFiles = await collectComposeFiles(root, [
        { path: workflowPath, source: workflow },
      ])

      assert.deepEqual(
        composeFiles.map(({ path }) => path),
        [resolve(root, 'compose.yaml')],
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('clears case pattern state before tracking a later subshell directory change', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-case-subshell-'))
  const serviceDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          case "$MODE" in test) : ;; esac',
    '          (cd services/api; ./cleanup.sh)',
    '          docker compose up',
  ].join('\n')

  try {
    await mkdir(serviceDirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )
    await writeFile(join(serviceDirectory, 'compose.yaml'), 'services: {}\n')

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'compose.yaml')],
    )
    assert.deepEqual(
      findDockerSafetyViolations(composeFiles[0].source, composeFiles[0].path).map(
        ({ message }) => message,
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('resolves Compose files separately for each invocation in a workflow step', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-per-invocation-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          docker compose -f custom.yml up',
    '          docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), 'services: {}\n')
    await writeFile(join(root, 'compose.yaml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml'), resolve(root, 'compose.yaml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans a Compose file passed as an attached -f argument', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-attached-compose-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  substitution:',
    '    steps:',
    '      - run: $(docker compose -f custom.yml up)',
    '  subshell:',
    '    steps:',
    '      - run: (docker compose -fcustom.yml up)',
    '  absolute:',
    '    steps:',
    '      - run: /usr/bin/docker compose --file=custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files after Docker root options', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-docker-root-option-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: docker --context remote compose -f custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files when step items align with the steps key', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-indentless-steps-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '    - run: docker compose -f custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a Compose command is in an unparsed workflow step', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-unparsed-step-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '  - run: docker compose -f custom.yml up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
      /Cannot parse Docker Compose command in an unparsed workflow step/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files after shell line continuations', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-continuation-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          docker compose \\',
    '            -f custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files after global options with values', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-global-option-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: docker compose --context remote -f custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans every Compose invocation after a single ampersand and inside substitutions', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-ampersand-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: docker compose -f first.yml up & docker compose -f second.yml up',
    '      - run: echo "$(docker compose -f third.yml up) $(docker compose -f fourth.yml up)"',
  ].join('\n')
  const emptyCompose = 'services: {}\n'
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'first.yml'), emptyCompose)
    await writeFile(join(root, 'second.yml'), fixedCompose)
    await writeFile(join(root, 'third.yml'), emptyCompose)
    await writeFile(join(root, 'fourth.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      ['first.yml', 'second.yml', 'third.yml', 'fourth.yml'].map(file => resolve(root, file)),
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing', 'fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('ignores apostrophe comments when finding subsequent Compose commands', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-comment-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    "          # don't treat this apostrophe as shell quoting",
    '          docker compose -f first.yml up',
    '          docker compose -f second.yml up',
  ].join('\n')
  const emptyCompose = 'services: {}\n'
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'first.yml'), emptyCompose)
    await writeFile(join(root, 'second.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'first.yml'), resolve(root, 'second.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('ignores unrelated shell flags before a Compose command', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-unrelated-shell-flags-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: curl -fsSL https://example.test/x | sh && docker compose up',
    '      - run: docker compose rm -f',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    assert.deepEqual(
      await collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      [],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a Compose -f option has no file value', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-missing-compose-option-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose -f'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve explicit Compose file option/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('resolves Compose files using the job default run working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-defaults-'))
  const subdirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    defaults:',
    '      run:',
    '        working-directory: services/api',
    '    steps:',
    '      - name: Start services',
    '        run: docker compose -f custom-compose.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(subdirectory, { recursive: true })
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom-compose.yml'), 'services: {}\n')
    await writeFile(join(subdirectory, 'custom-compose.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'services/api/custom-compose.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when an explicit Compose file reference is dynamic', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-compose-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: custom-compose.yml',
    '    steps:',
    '      - name: Start services',
    '        run: docker compose -f "$COMPOSE_FILE" up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'custom-compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
      /Cannot statically resolve explicit Compose file reference/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed for a dynamic workflow working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-working-directory-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - name: Start services',
    '        working-directory: ${{ env.DIR }}',
    '        run: docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve workflow working directory/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files selected by a job COMPOSE_FILE environment value', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: "services/api/custom-compose.yml" # compose file selected',
    '    steps:',
    '      - run: docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await mkdir(join(root, 'services', 'api'), { recursive: true })
    await writeFile(join(root, 'services', 'api', 'custom-compose.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'services/api/custom-compose.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files selected by shell COMPOSE_FILE assignments', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-shell-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  inline:',
    '    steps:',
    '      - run: COMPOSE_FILE=inline-compose.yml docker compose up',
    '  exported:',
    '    steps:',
    '      - run: | # compose setup',
    '          export COMPOSE_FILE=exported-compose.yml',
    '          docker compose up',
    '  inherited-exported:',
    '    env:',
    '      COMPOSE_FILE: inherited-compose.yml',
    '    steps:',
    '      - run: |',
    '          COMPOSE_FILE=assigned-compose.yml',
    '          docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'inline-compose.yml'), fixedCompose)
    await writeFile(join(root, 'exported-compose.yml'), fixedCompose)
    await writeFile(join(root, 'assigned-compose.yml'), fixedCompose)
    await writeFile(join(root, 'inherited-compose.yml'), 'services: {}\n')

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [
        resolve(root, 'inline-compose.yml'),
        resolve(root, 'exported-compose.yml'),
        resolve(root, 'assigned-compose.yml'),
      ],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing', 'fixed host-port publishing', 'fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files exported by shell attribute builtins', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-shell-compose-attributes-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const declarations = [
    ['declare -x COMPOSE_FILE=declared.yml', 'declared.yml'],
    ['typeset -x COMPOSE_FILE=typed.yml', 'typed.yml'],
    ['typeset -gx COMPOSE_FILE=global-typed.yml', 'global-typed.yml'],
    ['readonly -x COMPOSE_FILE=readonly.yml', 'readonly.yml'],
  ]
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')

    for (const [declaration, fileName] of declarations) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        `          ${declaration}`,
        '          docker compose up',
      ].join('\n')
      await writeFile(join(root, fileName), fixedCompose)

      const composeFiles = await collectComposeFiles(
        root,
        [{ path: workflowPath, source: workflow }],
        {},
      )

      assert.deepEqual(
        composeFiles.map(({ path }) => path),
        [resolve(root, fileName)],
      )
      assert.deepEqual(
        composeFiles.flatMap(({ path, source }) =>
          findDockerSafetyViolations(source, path).map(({ message }) => message),
        ),
        ['fixed host-port publishing'],
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed for shell assignment builtins that do not export COMPOSE_FILE', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-shell-compose-unexported-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const assignments = [
    'declare COMPOSE_FILE=unexported.yml',
    'typeset COMPOSE_FILE=unexported.yml',
    'readonly COMPOSE_FILE=unexported.yml',
  ]

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'unexported.yml'), 'services: {}\n')

    for (const assignment of assignments) {
      const workflow = [
        'jobs:',
        '  check:',
        '    steps:',
        '      - run: |',
        `          ${assignment}`,
        '          docker compose up',
      ].join('\n')
      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
        /Cannot statically resolve COMPOSE_FILE/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed for unexported shell COMPOSE_FILE assignments and mutations', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-shell-compose-mutations-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'
  const cases = [
    { script: ['COMPOSE_FILE=unexported.yml', 'docker compose up'] },
    {
      script: ['unset COMPOSE_FILE', 'docker compose up'],
      environment: ['    env:', '      COMPOSE_FILE: safe.yml'],
    },
    {
      script: ['read COMPOSE_FILE', 'docker compose up'],
      environment: ['    env:', '      COMPOSE_FILE: safe.yml'],
    },
    {
      script: ["printf -v COMPOSE_FILE '%s' evil.yml", 'docker compose up'],
      environment: ['    env:', '      COMPOSE_FILE: safe.yml'],
    },
  ]

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), fixedCompose)
    await writeFile(join(root, 'evil.yml'), fixedCompose)
    await writeFile(join(root, 'unexported.yml'), 'services: {}\n')
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')

    for (const { script, environment = [] } of cases) {
      const workflow = [
        'jobs:',
        '  check:',
        ...environment,
        '    steps:',
        '      - run: |',
        ...script.map(line => `          ${line}`),
      ].join('\n')

      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
        /Cannot statically resolve COMPOSE_FILE/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('tracks COMPOSE_FILE exported through the builtin wrapper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-builtin-compose-export-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const exportCommands = [
    'builtin export COMPOSE_FILE=evil.yml',
    'command export COMPOSE_FILE=evil.yml',
    'command -p export COMPOSE_FILE=evil.yml',
    'builtin command export COMPOSE_FILE=evil.yml',
  ]
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'evil.yml'), fixedCompose)
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')

    for (const exportCommand of exportCommands) {
      const workflow = [
        'jobs:',
        '  check:',
        '    env:',
        '      COMPOSE_FILE: safe.yml',
        '    steps:',
        '      - run: |',
        `          ${exportCommand}`,
        '          docker compose up',
      ].join('\n')
      const composeFiles = await collectComposeFiles(
        root,
        [{ path: workflowPath, source: workflow }],
        {},
      )

      assert.deepEqual(
        composeFiles.map(({ path }) => path),
        [resolve(root, 'evil.yml')],
      )
      assert.deepEqual(
        composeFiles.flatMap(({ path, source }) =>
          findDockerSafetyViolations(source, path).map(({ message }) => message),
        ),
        ['fixed host-port publishing'],
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed on dynamic Compose file mutations', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-compose-mutation-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'
  const cases = [
    {
      script: ["CMD='export COMPOSE_FILE=evil.yml'", 'eval "$CMD"', 'docker compose up'],
      environment: false,
    },
    {
      script: ["CMD='export COMPOSE_FILE=evil.yml'", 'if eval "$CMD"; then docker compose up; fi'],
    },
    {
      script: [
        "CMD='export COMPOSE_FILE=evil.yml'",
        'while eval "$CMD"; do docker compose up; break; done',
      ],
    },
    {
      script: ["X='COMPOSE_FILE=evil.yml'", 'export "$X"', 'docker compose up'],
    },
    {
      script: ["X='COMPOSE_FILE=evil.yml'", 'export `printf %s "$X"`', 'docker compose up'],
    },
    {
      script: ['SCRIPT=change-compose-file.sh', 'source "$SCRIPT"', 'docker compose up'],
      environment: false,
    },
    {
      script: ['SCRIPT=change-compose-file.sh', '. "$SCRIPT"', 'docker compose up'],
      environment: false,
    },
    {
      script: ["EXPR='COMPOSE_FILE=0'", 'let "$EXPR"', 'docker compose up'],
    },
    ...['declare', 'typeset', 'local', 'readonly'].map(builtin => ({
      script: [
        "X='COMPOSE_FILE=evil.yml'",
        ...(builtin === 'local'
          ? ['set_compose_file() { local "$X"; }', 'set_compose_file']
          : [`${builtin} "$X"`]),
        'docker compose up',
      ],
    })),
  ]

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'evil.yml'), fixedCompose)
    await writeFile(join(root, '0'), fixedCompose)
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')
    await writeFile(join(root, 'change-compose-file.sh'), 'export COMPOSE_FILE=evil.yml\n')

    for (const { script, environment = true } of cases) {
      const workflow = [
        'jobs:',
        '  check:',
        ...(environment ? ['    env:', '      COMPOSE_FILE: safe.yml'] : []),
        '    steps:',
        '      - run: |',
        ...script.map(line => `          ${line}`),
      ].join('\n')

      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
        /Cannot statically resolve COMPOSE_FILE/,
        `Expected rejection for: ${script.join('; ')}`,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('allows dynamic exports unrelated to Compose file selection', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-unrelated-dynamic-export-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: safe.yml',
    '    steps:',
    '      - run: |',
    '          export PATH="$PATH:$GITHUB_WORKSPACE/bin"',
    '          docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')
    await writeFile(join(root, 'compose.yaml'), fixedCompose)

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'safe.yml')],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a literal COMPOSE_FILE export is in a compound condition', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-conditional-compose-export-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: safe.yml',
    '    steps:',
    '      - run: |',
    '          if export COMPOSE_FILE=ci.compose.yml; then docker compose up; fi',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')
    await writeFile(join(root, 'ci.compose.yml'), fixedCompose)

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve COMPOSE_FILE/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when Compose file options come from an argument expansion', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-option-expansion-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_ARGS: -f ci.compose.yml',
    '    steps:',
    '      - run: docker compose $COMPOSE_ARGS up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(join(root, 'ci.compose.yml'), fixedCompose)

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve Compose option arguments/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scopes inline shell COMPOSE_FILE assignments to their Compose invocation', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-scoped-shell-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          COMPOSE_FILE=custom-compose.yml docker compose config',
    '          docker compose up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom-compose.yml'), 'services: {}\n')
    await writeFile(join(root, 'compose.yaml'), fixedCompose)

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.ok(composeFiles.some(({ path }) => path === resolve(root, 'custom-compose.yml')))
    assert.ok(composeFiles.some(({ path }) => path === resolve(root, 'compose.yaml')))
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed for Compose options that alter file discovery', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-discovery-options-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const sources = [
    [
      'docker compose --env-file compose.env up',
      /Cannot statically resolve Compose option "--env-file"/,
    ],
    [
      'docker compose --project-directory=services/api up',
      /Cannot statically resolve Compose option "--project-directory"/,
    ],
  ]

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    for (const [command, expectedError] of sources) {
      const workflow = `jobs:\n  check:\n    steps:\n      - run: ${command}`
      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
        expectedError,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a shell COMPOSE_FILE assignment is dynamic', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-shell-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          export COMPOSE_FILE="$CONFIG_FILE"',
    '          docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve COMPOSE_FILE/,
    )

    const unsupportedAssignment = [
      'jobs:',
      '  check:',
      '    steps:',
      '      - run: if COMPOSE_FILE="$CONFIG_FILE" docker compose up',
    ].join('\n')
    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: unsupportedAssignment }], {}),
      /Cannot statically resolve shell COMPOSE_FILE assignment/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when a previous step writes COMPOSE_FILE to GITHUB_ENV', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-github-env-compose-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: |',
    '          cat >> "$GITHUB_ENV" <<EOF',
    '          COMPOSE_FILE=custom.yml',
    '          EOF',
    '      - run: docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve COMPOSE_FILE written to GITHUB_ENV/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans every Compose file selected by COMPOSE_FILE in the working directory .env', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-dotenv-'))
  const workingDirectory = join(root, 'services', 'api')
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    defaults:',
    '      run:',
    '        working-directory: services/api',
    '    steps:',
    '      - run: docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await mkdir(workingDirectory, { recursive: true })
    await writeFile(
      join(workingDirectory, '.env'),
      "COMPOSE_FILE='base.yml:unsafe.yml' # compose files\n",
    )
    await writeFile(join(workingDirectory, 'base.yml'), 'services: {}\n')
    await writeFile(
      join(workingDirectory, 'unsafe.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      {},
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(workingDirectory, 'base.yml'), resolve(workingDirectory, 'unsafe.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans Compose files selected by the runner COMPOSE_FILE environment value', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-runner-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose up'
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'runner-compose.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(
      root,
      [{ path: workflowPath, source: workflow }],
      { COMPOSE_FILE: 'runner-compose.yml' },
    )

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'runner-compose.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed for a dynamic workflow COMPOSE_FILE value', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: ${{ vars.COMPOSE_FILE }}',
    '    steps:',
    '      - run: docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve COMPOSE_FILE/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed when COMPOSE_FILE in .env cannot be resolved statically', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-dynamic-dotenv-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = ['jobs:', '  check:', '    steps:', '      - run: docker compose up'].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, '.env'), 'COMPOSE_FILE=$COMPOSE_CONFIG\n')

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically resolve COMPOSE_FILE/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails when a COMPOSE_FILE environment value does not identify a file', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-missing-compose-env-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    env:',
    '      COMPOSE_FILE: missing-compose.yml',
    '    steps:',
    '      - run: docker compose up',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Explicit Compose file does not exist/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails when an explicit Compose file does not exist', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-missing-compose-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose -f missing.yml up'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
      /Explicit Compose file does not exist/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('skips missing files only for default Compose name probes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-default-compose-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose up'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })

    assert.deepEqual(
      await collectComposeFiles(root, [{ path: workflowPath, source: workflow }]),
      [],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('scans the default Compose override file', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-override-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose up'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'compose.override.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"',
    )

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'compose.yaml'), resolve(root, 'compose.override.yaml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed on Compose include and extends file references', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-references-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose up'
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'
  const configs = [
    'include:\n  - path: referenced.yml\nservices: {}\n',
    "'include':\n  - path: referenced.yml\nservices: {}\n",
    "{'include': [{path: referenced.yml}], services: {}}\n",
    'services:\n  web:\n    extends:\n      file: referenced.yml\n      service: base\n',
    "services:\n  web:\n    'extends':\n      'file': referenced.yml\n      service: base\n",
    "services: {web: {'extends': {'file': referenced.yml, service: base}}}\n",
  ]

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'referenced.yml'), fixedCompose)

    for (const config of configs) {
      await writeFile(join(root, 'compose.yaml'), config)
      await assert.rejects(
        collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
        /Cannot statically scan Compose include or extends.file/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('fails closed on Compose anchors and aliases that can hide port mappings', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-compose-aliases-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = 'jobs:\n  check:\n    steps:\n      - run: docker compose up'
  const compose = [
    'x-dbports: &dbports',
    '  - "5432:5432"',
    'services:',
    '  db:',
    '    ports: *dbports',
  ].join('\n')

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), compose)

    await assert.rejects(
      collectComposeFiles(root, [{ path: workflowPath, source: workflow }], {}),
      /Cannot statically scan YAML anchors or aliases/,
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed on anchors and aliases in an in-scope workflow', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-workflow-aliases-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: inference-x64',
        '    strategy:',
        '      matrix:',
        '        dbports: &dbports ["5432:5432"]',
        '    services:',
        '      postgres:',
        '        image: postgres',
        '        ports: *dbports',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically scan YAML anchors or aliases in .*check\.yml/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI exits nonzero for a violating in-scope workflow', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: inference-x64',
        '    steps:',
        '      - run: docker run --publish "127.0.0.1:5432:5432" postgres',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:5: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans Docker commands in quoted workflow job keys', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-quoted-job-key-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  "check":',
        '    runs-on: rari',
        '    steps:',
        '      - run: docker run -p 5432:5432 postgres',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:5: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI follows a helper after a column-one comment below steps', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-comment-before-step-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '# start database helper',
        '      - run: bash ./start-db.sh',
        '        working-directory: hack',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'hack', 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /hack\/compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI keeps top-level YAML comments inside job ranges', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-job-comment-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '# runner configuration follows',
        '    runs-on: rari',
        '    steps:',
        '      - run: docker run -p 5432:5432 postgres',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:6: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans run mappings that are not owned by a parsed workflow step', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-unowned-run-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      ['jobs:', '  check:', '    runs-on: rari', '    run: docker system prune -af'].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:4: Docker system prune is not allowed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans COMPOSE_FILE from step env after a multiline run block', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-step-env-after-run-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          docker compose up',
        '        env:',
        '          COMPOSE_FILE: unsafe.yml',
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'unsafe.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /unsafe\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans Compose files selected by a flow-style step environment', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-flow-compose-env-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - env: { COMPOSE_FILE: ci.compose.yml }',
        '        run: docker compose up',
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'ci.compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /ci\.compose\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans Compose files selected by a commented block step environment', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-commented-compose-env-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: docker compose up',
        '        env:',
        '        # Compose file used by this step',
        '          COMPOSE_FILE: ci.compose.yml',
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'ci.compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /ci\.compose\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans Compose files selected by a multiline flow-style step environment', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-multiline-flow-compose-env-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - env: {',
        '          COMPOSE_FILE: ci.compose.yml',
        '        }',
        '        run: docker compose up',
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'ci.compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /ci\.compose\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI exits nonzero for variable Docker host-port publishes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-variable-publish-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: inference-x64',
        '    steps:',
        '      - run: docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" -p "$HOST_PORT:5432" postgres',
        '      - run: docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" --publish "$HOST_PORT:5432" postgres',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:5: fixed host-port publishing/)
    assert.match(result.stderr, /check\.yml:6: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans fixed ports and global prune on rari runners', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-rari-runner-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: docker run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" -p 5432:5432 postgres',
        '      - run: docker system prune -af',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:5: fixed host-port publishing/)
    assert.match(result.stderr, /check\.yml:6: Docker system prune is not allowed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans fixed ports on tiered rari runners', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-rari-tier-runner-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari-large',
        '    steps:',
        '      - run: docker compose up',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI excludes Namespace runner jobs when a workflow also has a Gitea runner job', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-mixed-runner-scope-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  upstream:',
        '    runs-on: namespace-profile-rari-linux-amd64',
        '    steps:',
        '      - run: docker run -p 5432:5432 postgres',
        '      - run: docker compose up',
        '  shared-engine:',
        '    runs-on: rari',
        '    steps:',
        '      - run: echo checked',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stdout, /Docker workflow safety passed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans Docker commands in four-space-indented workflow jobs', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-indented-jobs-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '    check:',
        '      runs-on: rari-large',
        '      steps:',
        '        - run: docker run -p 5432:5432 postgres',
        '        - run: docker system prune -af',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:5: fixed host-port publishing/)
    assert.match(result.stderr, /check\.yml:6: Docker system prune is not allowed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scopes service ports to the job runner', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-scoped-service-ports-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  upstream:',
        '    runs-on: namespace-profile-rari-linux-amd64',
        '    services:',
        '      upstream-db:',
        '        image: postgres',
        '        ports:',
        '          - "127.0.0.1:5432:5432"',
        '  shared-engine:',
        '    runs-on: rari',
        '    services:',
        '      shared-db:',
        '        image: postgres',
        '        ports:',
        '          - "127.0.0.1:5433:5432"',
        '    steps:',
        '      - run: echo checked',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /check\.yml:14: fixed host-port publishing/)
    assert.doesNotMatch(result.stderr, /check\.yml:8: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI does not scan excluded Docker commands when an in-scope job has only uses steps', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-uses-only-job-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  upstream:',
        '    runs-on: namespace-profile-rari-linux-amd64',
        '    steps:',
        '      - run: docker run -p 5432:5432 postgres',
        '  shared-engine:',
        '    runs-on: rari',
        '    steps:',
        '      - uses: actions/checkout@v4',
      ].join('\n'),
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stdout, /Docker workflow safety passed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI resolves in-scope runner labels from a matrix expression', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-matrix-runner-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    strategy:',
        '      matrix:',
        '        runner: [namespace-profile-rari-linux-amd64, rari]',
        '    runs-on: $' + '{{ matrix.runner }}',
        '    steps:',
        '      - run: docker compose up',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, result.stdout + '\n' + result.stderr)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI excludes runner matrix legs removed by exclude entries', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-excluded-matrix-runner-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  excluded-matrix:',
        '    strategy:',
        '      matrix:',
        '        runner: [namespace-profile-rari-linux-amd64, rari]',
        '        exclude:',
        '          - runner: rari',
        '    runs-on: $' + '{{ matrix.runner }}',
        '    steps:',
        '      - run: docker compose up',
        '  shared-engine:',
        '    runs-on: rari',
        '    steps:',
        '      - run: echo checked',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 0, result.stdout + '\n' + result.stderr)
    assert.match(result.stdout, /Docker workflow safety passed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI excludes runner values when every multi-axis combination is excluded', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-excluded-matrix-combinations-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  excluded-matrix:',
        '    strategy:',
        '      matrix:',
        '        runner: [namespace-profile-rari-linux-amd64, rari]',
        '        node: [20, 22]',
        '        exclude:',
        '          - runner: rari',
        '            node: 20',
        '          - runner: rari',
        '            node: 22',
        '    runs-on: $' + '{{ matrix.runner }}',
        '    steps:',
        '      - run: docker compose up',
        '  shared-engine:',
        '    runs-on: rari',
        '    steps:',
        '      - run: echo checked',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 0, result.stdout + '\n' + result.stderr)
    assert.match(result.stdout, /Docker workflow safety passed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI retains a runner value when one matrix combination survives exclusions', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-surviving-matrix-combination-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  matrix:',
        '    strategy:',
        '      matrix:',
        '        runner: [namespace-profile-rari-linux-amd64, rari]',
        '        node: [20, 22]',
        '        exclude:',
        '          - runner: rari',
        '            node: 20',
        '    runs-on: $' + '{{ matrix.runner }}',
        '    steps:',
        '      - run: docker compose up',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, result.stdout + '\n' + result.stderr)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a repository shell helper invoked by an in-scope workflow', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-invoked-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: bash ./scripts/start-test-db.sh',
      ].join('\n'),
    )
    await writeFile(join(root, 'scripts', 'start-test-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans nested repository shell helpers invoked by a workflow helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-nested-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts', 'nested'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: bash ./scripts/start-test-db.sh',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'scripts', 'start-test-db.sh'),
      'bash ./scripts/nested/start-test-db-inner.sh\n',
    )
    await writeFile(
      join(root, 'scripts', 'nested', 'start-test-db-inner.sh'),
      'docker compose up\n',
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI resolves direct Compose commands inside shell -c after a directory change', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-shell-c-compose-cwd-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        "      - run: bash -c 'cd hack && docker compose up'",
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'hack', 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /hack[/\\]compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI resolves explicit Compose files inside shell -c from the nested working directory', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-shell-c-compose-file-cwd-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        "      - run: bash -c 'cd hack && docker compose -f ci.compose.yml up'",
      ].join('\n'),
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(join(root, 'hack', 'ci.compose.yml'), 'services: {}\n')

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 0, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stdout, /Docker workflow safety passed/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when wrappers hide nested shell directory changes', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-nested-shell-cwd-'))
  const workflowDirectory = join(root, '.github', 'workflows')
  const commands = [
    "timeout 60 bash -c 'cd hack && docker compose up'",
    'eval "cd hack && docker compose up"',
  ]

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'hack', 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    for (const command of commands) {
      await writeFile(
        join(workflowDirectory, 'check.yml'),
        ['jobs:', '  check:', '    runs-on: rari', '    steps:', `      - run: ${command}`].join(
          '\n',
        ),
      )

      const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

      assert.equal(result.status, 1, `${command}\n${result.stdout}\n${result.stderr}`)
      assert.match(result.stderr, /Cannot statically resolve nested shell working directory/)
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when a sourced helper may change Compose file selection', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-source-compose-file-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(join(root, 'hack', 'setup.sh'), 'export COMPOSE_FILE=ci.compose.yml\n')
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'ci.compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    for (const sourceCommand of ['source ./hack/setup.sh', 'builtin source ./hack/setup.sh']) {
      await writeFile(
        join(workflowDirectory, 'check.yml'),
        [
          'jobs:',
          '  check:',
          '    runs-on: rari',
          '    steps:',
          '      - run: |',
          `          ${sourceCommand}`,
          '          docker compose up',
        ].join('\n'),
      )

      const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

      assert.equal(result.status, 1, `${sourceCommand}\n${result.stdout}\n${result.stderr}`)
      assert.match(
        result.stderr,
        /Cannot statically resolve COMPOSE_FILE state from sourced script/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when eval sources a helper before Compose discovery', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-eval-source-'))
  const workflowDirectory = join(root, '.github', 'workflows')
  const commands = [
    'eval "source ./hack/setup.sh"; docker compose up',
    'eval "source ./hack/setup.sh"; bash ./start-db.sh',
  ]

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(join(root, 'hack', 'setup.sh'), 'export COMPOSE_FILE=hack/unsafe.yml\n')
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'hack', 'unsafe.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    for (const command of commands) {
      await writeFile(
        join(workflowDirectory, 'check.yml'),
        [
          'jobs:',
          '  check:',
          '    runs-on: rari',
          '    steps:',
          '      - run: |',
          '          ' + command,
        ].join('\n'),
      )

      const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

      assert.equal(result.status, 1, command + '\n' + result.stdout + '\n' + result.stderr)
      assert.match(
        result.stderr,
        /Cannot statically resolve (?:COMPOSE_FILE state from sourced script|invoked script path|sourced shell command)/,
      )
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI follows exported COMPOSE_FILE into a workflow helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-helper-compose-file-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    env:',
        '      COMPOSE_FILE: safe.yml',
        '    steps:',
        '      - run: |',
        '          export COMPOSE_FILE=unsafe.yml',
        '          bash ./scripts/start-test-db.sh',
      ].join('\n'),
    )
    await writeFile(join(root, 'scripts', 'start-test-db.sh'), 'docker compose up\n')
    await writeFile(join(root, 'safe.yml'), 'services: {}\n')
    await writeFile(
      join(root, 'unsafe.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /unsafe\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when a sourced helper changes Compose selection for a later helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-source-compose-file-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          source ./hack/setup.sh',
        '          bash ./hack/start-db.sh',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'setup.sh'), 'export COMPOSE_FILE=ci.compose.yml\n')
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'hack', 'ci.compose.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically resolve (?:COMPOSE_FILE|invoked script path)/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed on relative helpers after a sourced script may change directories', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-source-helper-cwd-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          source ./hack/setup.sh',
        '          bash ./start-db.sh',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'setup.sh'), 'cd hack\n')
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')
    await writeFile(
      join(root, 'hack', 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically resolve invoked script path/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a directly invoked extensionless repository helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-extensionless-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: scripts/start-test-db',
      ].join('\n'),
    )
    await writeFile(join(root, 'scripts', 'start-test-db'), '#!/bin/sh\ndocker compose up\n', {
      mode: 0o755,
    })
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans an extensionless helper passed directly to a shell interpreter', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-bare-interpreter-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      ['jobs:', '  check:', '    runs-on: rari', '    steps:', '      - run: bash start-db'].join(
        '\n',
      ),
    )
    await writeFile(join(root, 'start-db'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a directly invoked Bash-suffixed repository helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-bash-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: scripts/start-test-db.bash',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'scripts', 'start-test-db.bash'),
      '#!/usr/bin/env bash\ndocker compose up\n',
      { mode: 0o755 },
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a directly invoked Zsh-suffixed repository helper', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-zsh-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: scripts/start-test-db.zsh',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'scripts', 'start-test-db.zsh'),
      '#!/usr/bin/env zsh\ndocker compose up\n',
      { mode: 0o755 },
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI detects directly invoked shell helpers from their shebang', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-ksh-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'scripts'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: scripts/start-test-db.ksh',
      ].join('\n'),
    )
    await writeFile(
      join(root, 'scripts', 'start-test-db.ksh'),
      '#!/usr/bin/env ksh\ndocker compose up\n',
      { mode: 0o755 },
    )
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed for a dynamic repository helper path', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-dynamic-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: bash "$GITHUB_WORKSPACE/hack/start-db.sh"',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically resolve invoked script path/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans repository helpers invoked by shell -c commands', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-shell-c-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        "      - run: bash -c 'bash hack/start-db.sh'",
        '      - run: sh -c "./hack/start-db.sh"',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI resolves helper cwd and COMPOSE_FILE inside shell -c commands', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-shell-c-state-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        "      - run: bash -c 'cd hack; export COMPOSE_FILE=unsafe.yml; ./start-db.sh'",
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'hack', 'unsafe.yml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /hack[/\\]unsafe\.yml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when shell -c makes a conditional directory change', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-shell-c-conditional-cd-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        "      - run: bash -c 'cd hack && ./start-db.sh'",
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(join(root, 'compose.yaml'), 'services: {}\n')

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically resolve invoked script path/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a helper executable stored in a literal shell variable', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-variable-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          HELPER=./hack/start-db.sh',
        '          "$HELPER"',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a helper used as the condition command with equals arguments', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-helper-condition-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          HELPER=./hack/start-db.sh',
        '          if "$HELPER" = x; then',
        '            true',
        '          fi',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans helpers in command substitutions inside double bracket tests', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-helper-test-substitution-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          [[ $(./hack/start-db.sh) = x ]]',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI does not let a stray double bracket hide later helper discovery', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-stray-double-bracket-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          echo [[',
        '          ./hack/start-db.sh',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI scans a helper executable exported through a shell variable', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-exported-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          export HELPER=./hack/start-db.sh',
        '          "$HELPER"',
      ].join('\n'),
    )
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /compose\.yaml:3: fixed host-port publishing/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI fails closed when read supplies a helper command variable', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cli-read-helper-'))
  const workflowDirectory = join(root, '.github', 'workflows')

  try {
    await mkdir(workflowDirectory, { recursive: true })
    await writeFile(
      join(workflowDirectory, 'check.yml'),
      [
        'jobs:',
        '  check:',
        '    runs-on: rari',
        '    steps:',
        '      - run: |',
        '          read -r HELPER',
        '          "$HELPER"',
      ].join('\n'),
    )
    await mkdir(join(root, 'hack'), { recursive: true })
    await writeFile(join(root, 'hack', 'start-db.sh'), 'docker compose up\n')
    await writeFile(
      join(root, 'compose.yaml'),
      'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"\n',
    )

    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Cannot statically resolve invoked script path/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('CLI exits nonzero when .github/workflows is missing', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-no-workflows-'))

  try {
    const result = spawnSync(process.execPath, [scriptPath], { cwd: root, encoding: 'utf8' })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /No workflow files found/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('smoke container name includes all fork build matrix dimensions', async () => {
  const workflow = await readFile(new URL('../workflows/fork-build.yml', import.meta.url), 'utf8')
  const arm64Start = workflow.indexOf('  build-arm64:\n')
  const nextJob = workflow.indexOf('\n  check-snapshot-profile-diagnostic:', arm64Start)
  assert.notEqual(arm64Start, -1)
  assert.notEqual(nextJob, -1)
  assert.doesNotMatch(
    workflow.slice(arm64Start, nextJob),
    /Smoke-test packaged Linux x64 binary on the production base image/,
  )

  assert.deepEqual(
    findDockerSafetyViolations(workflow, '.github/workflows/fork-build.yml').map(
      ({ message }) => message,
    ),
    [],
  )
})

test('smoke cleanup exits nonzero when removing the container fails', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-cleanup-'))

  try {
    const workflow = await readFile(new URL('../workflows/fork-build.yml', import.meta.url), 'utf8')
    const containerCreate = workflow.indexOf('          docker create --name')
    assert.notEqual(containerCreate, -1)
    const cleanupStart = workflow.indexOf('          cleanup() {', containerCreate)
    const cleanupEnd = workflow.indexOf('          trap cleanup EXIT', cleanupStart)
    assert.notEqual(cleanupStart, -1)
    assert.notEqual(cleanupEnd, -1)
    const cleanupScript = workflow
      .slice(cleanupStart, cleanupEnd)
      .split('\n')
      .map(line => line.replace(/^ {10}/, ''))
      .join('\n')
    assert.match(cleanupScript, /docker rm --force/)
    const bin = join(root, 'bin')
    await mkdir(bin)
    const dockerPath = join(bin, 'docker')
    await writeFile(dockerPath, '#!/bin/sh\nexit 17\n')
    await chmod(dockerPath, 0o755)

    const result = spawnSync('bash', ['-c', `${cleanupScript}\ntrap cleanup EXIT\nexit 0`], {
      cwd: root,
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        smoke_container: 'rari-smoke-test',
      },
    })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Failed to remove smoke container rari-smoke-test/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('ARM64 sysroot cleanup exits nonzero when removing the container fails', async () => {
  const root = await mkdtemp(join(tmpdir(), 'docker-safety-sysroot-cleanup-'))

  try {
    const workflow = await readFile(new URL('../workflows/fork-build.yml', import.meta.url), 'utf8')
    const sysrootStep = workflow.indexOf('      - name: Prepare ARM64 sysroot')
    assert.notEqual(sysrootStep, -1)
    const cleanupStart = workflow.indexOf('          cleanup() {', sysrootStep)
    const cleanupEnd = workflow.indexOf('          trap cleanup EXIT', cleanupStart)
    assert.notEqual(cleanupStart, -1)
    assert.notEqual(cleanupEnd, -1)
    const cleanupScript = workflow
      .slice(cleanupStart, cleanupEnd)
      .split('\n')
      .map(line => line.replace(/^ {10}/, ''))
      .join('\n')
    assert.match(cleanupScript, /docker rm "\$arm64_sysroot_container"/)
    const bin = join(root, 'bin')
    await mkdir(bin)
    const dockerPath = join(bin, 'docker')
    await writeFile(dockerPath, '#!/bin/sh\nexit 17\n')
    await chmod(dockerPath, 0o755)

    const result = spawnSync('bash', ['-c', `${cleanupScript}\ntrap cleanup EXIT\nexit 0`], {
      cwd: root,
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        arm64_sysroot_container: 'rari-arm64-sysroot-test',
      },
    })

    assert.equal(result.status, 1, `${result.stdout}\n${result.stderr}`)
    assert.match(result.stderr, /Failed to remove ARM64 sysroot container rari-arm64-sysroot-test/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('reads the uppercase -H root option before the subcommand', async () => {
  assert.deepEqual(
    findDockerSafetyViolations('docker -H tcp://host run --name fixed alpine').map(
      ({ message }) => message,
    ),
    ['container name is not unique to this job'],
  )

  const root = await mkdtemp(join(tmpdir(), 'docker-safety-uppercase-host-'))
  const workflowPath = join(root, '.github', 'workflows', 'check.yml')
  const workflow = [
    'jobs:',
    '  check:',
    '    steps:',
    '      - run: docker -H host compose -f custom.yml up',
  ].join('\n')
  const fixedCompose = 'services:\n  db:\n    ports:\n      - "127.0.0.1:5432:5432"'

  try {
    await mkdir(join(root, '.github', 'workflows'), { recursive: true })
    await writeFile(join(root, 'custom.yml'), fixedCompose)

    const composeFiles = await collectComposeFiles(root, [{ path: workflowPath, source: workflow }])

    assert.deepEqual(
      composeFiles.map(({ path }) => path),
      [resolve(root, 'custom.yml')],
    )
    assert.deepEqual(
      composeFiles.flatMap(({ path, source }) =>
        findDockerSafetyViolations(source, path).map(({ message }) => message),
      ),
      ['fixed host-port publishing'],
    )
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('reads the subcommand after container, image, volume, network and system groups', () => {
  const nameViolation = ['container name is not unique to this job']
  assert.deepEqual(
    findDockerSafetyViolations('docker container run --name fixed alpine').map(
      ({ message }) => message,
    ),
    nameViolation,
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker container create --name fixed alpine').map(
      ({ message }) => message,
    ),
    nameViolation,
  )
  assert.deepEqual(
    findDockerSafetyViolations(
      'docker container run --name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB" alpine',
    ),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker network create rari-fixed').map(({ message }) => message),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker container prune -f').map(({ message }) => message),
    ['unfiltered Docker prune'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker container rm -f $(docker container ls -aq)').map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker container remove -f $(docker container list -aq)').map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
})

test('requires an every-container listing that emits identifiers for global removal', () => {
  for (const listing of ['docker ps -a -q', 'docker ps -qa', 'docker container ls -a -q']) {
    assert.deepEqual(
      findDockerSafetyViolations(`docker rm -f $(${listing})`).map(({ message }) => message),
      ['removing every Docker container'],
      listing,
    )
  }
  assert.deepEqual(
    findDockerSafetyViolations('docker rm -f $(docker ps -q)').map(({ message }) => message),
    [],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker rm $(docker ps -aq)').map(({ message }) => message),
    ['removing every Docker container'],
  )
  assert.deepEqual(
    findDockerSafetyViolations("docker rm -f $(docker ps -a --format '{{.ID}}')").map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
})

test('detects global container removal across lines in a shell script', () => {
  for (const script of [
    ['ids=$(docker ps -aq)', 'docker rm -f $ids'].join('\n'),
    ['docker rm -f $(', '  docker ps -aq', ')'].join('\n'),
  ]) {
    assert.deepEqual(
      findDockerSafetyViolations(script).map(({ message }) => message),
      ['removing every Docker container'],
      script,
    )
  }

  const workflow = [
    'jobs:',
    '  check:',
    '    runs-on: inference-x64',
    '    steps:',
    '      - run: |',
    '          ids=$(docker ps -aq)',
    '          docker rm -f $ids',
  ].join('\n')
  assert.deepEqual(
    findDockerSafetyViolations(workflow, '.github/workflows/check.yml').map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )

  const separateSteps = [
    'jobs:',
    '  check:',
    '    runs-on: inference-x64',
    '    steps:',
    '      - run: docker ps -aq',
    '      - run: docker rm -f $ids',
  ].join('\n')
  assert.deepEqual(findDockerSafetyViolations(separateSteps, '.github/workflows/check.yml'), [])
})

test('recognizes true assignments on Docker boolean flags when removing containers', () => {
  assert.deepEqual(
    findDockerSafetyViolations('docker rm --force=true $(docker ps --all=true --quiet=true)').map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker rm --force=false $(docker ps --all=false --quiet=true)'),
    [],
  )
})

test('recognizes true assignments on short Docker boolean flags when removing containers', () => {
  assert.deepEqual(
    findDockerSafetyViolations('docker rm -f=true $(docker ps -a=true -q=true)').map(
      ({ message }) => message,
    ),
    ['removing every Docker container'],
  )
  assert.deepEqual(
    findDockerSafetyViolations('docker rm -f=true $(docker ps -a=true -q=false)'),
    [],
  )
})

test('ignores dynamic ports and ports opened inside a container', () => {
  const name = '--name "rari-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"'
  const workflow = `docker run ${name} -p 5432 postgres\nserver --port 43819`
  const hostlessPublishes = [
    `docker run ${name} -p 5432-5434/udp postgres`,
    `docker run ${name} -p 127.0.0.1::5432 postgres`,
    `docker run ${name} -p [::1]::5432 postgres`,
  ]
  const compose = 'services:\n  db:\n    ports:\n      - "5432"'

  assert.deepEqual(findDockerSafetyViolations(workflow), [])
  for (const command of hostlessPublishes) {
    assert.deepEqual(findDockerSafetyViolations(command), [])
  }
  assert.deepEqual(findDockerSafetyViolations(compose), [])
})
