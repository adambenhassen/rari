import fs from 'node:fs'
import { stripTypeScriptTypes } from 'node:module'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import vm from 'node:vm'
import { describe, expect, it, vi } from 'vite-plus/test'

type FlightItem =
  | { type: 'line'; line: string; kind: 'row' | 'text' }
  | { type: 'binary'; b64: string }
type BinaryItem = Extract<FlightItem, { type: 'binary' }>

const isBinary = (item: Readonly<FlightItem>): item is BinaryItem => item.type === 'binary'

interface LiveFlightSource {
  consumeChunk: (value: Uint8Array) => void
  markStreamEnd: () => void
  tryDrainNext: () => FlightItem | null
  drainNext: () => Promise<FlightItem | null>
  collectAllRemainingText: (nonce?: string) => Promise<string>
}

function isFlightSourceFactory(value: unknown): value is () => LiveFlightSource {
  return typeof value === 'function'
}

function loadCreateLiveFlightSource(): () => LiveFlightSource {
  const sourcePath = path.resolve(
    path.dirname(fileURLToPath(import.meta.url)),
    '../../../crates/rari/src/rendering/layout/js/streaming_fizz.ts',
  )
  const source = stripTypeScriptTypes(fs.readFileSync(sourcePath, 'utf8'))
  const hook = 'rari.pumpRscElementStream = pumpRscElementStream'
  if (!source.includes(hook)) throw new Error(`streaming_fizz.ts no longer contains "${hook}"`)
  const exposed = source.replace(
    hook,
    `${hook}\n  rari.createLiveFlightSource = rariCreateLiveFlightSource`,
  )

  const sandbox: Record<string, unknown> = { TextDecoder, TextEncoder, btoa, console }
  sandbox.g = sandbox
  vm.runInNewContext(exposed, sandbox)
  const rari = sandbox['~rari']
  const create: unknown =
    typeof rari === 'object' && rari !== null
      ? Reflect.get(rari, 'createLiveFlightSource')
      : undefined
  if (!isFlightSourceFactory(create))
    throw new TypeError('failed to load rariCreateLiveFlightSource from streaming_fizz.ts')

  return create
}

const createLiveFlightSource = loadCreateLiveFlightSource()
const encoder = new TextEncoder()

function embed(chunks: readonly Uint8Array[]): FlightItem[] {
  const source = createLiveFlightSource()
  for (const chunk of chunks) source.consumeChunk(chunk)
  source.markStreamEnd()
  const items: FlightItem[] = []
  for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) items.push(item)

  return items
}

function splitInto(bytes: Uint8Array, size: number): Uint8Array[] {
  const chunks: Uint8Array[] = []
  for (let i = 0; i < bytes.length; i += size) chunks.push(bytes.subarray(i, i + size))

  return chunks
}

function concat(parts: readonly Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((sum, part) => sum + part.length, 0))
  let offset = 0
  for (const part of parts) {
    out.set(part, offset)
    offset += part.length
  }

  return out
}

function parsePushes(scripts: string): { text: string; binary: string[] } {
  let text = ''
  const binary: string[] = []
  for (const script of scripts.split('</script>').filter(Boolean)) {
    const json = script.slice(script.indexOf('.push(') + '.push('.length, -1)
    const item: unknown = JSON.parse(json)
    if (typeof item === 'string') text += item
    else if (Array.isArray(item) && item[0] === 2 && typeof item[1] === 'string')
      binary.push(item[1])
  }

  return { text, binary }
}

const decodeB64 = (b64: string) => Uint8Array.from(atob(b64), char => char.charCodeAt(0))

// Captured from React 19.3.1's own Flight output (ArrayBuffer, typed arrays, DataView). Binary rows
// are classified by their length-prefixed shape, so these tags are a check that React's binary rows
// stay binary, not the list the classification relies on.
const REACT_FLIGHT_FIXTURE = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  'fixtures/react-flight-binary-rows.txt',
)
const BINARY_ROW_TAGS = [
  ...new Set(
    [
      ...fs.readFileSync(REACT_FLIGHT_FIXTURE, 'utf8').matchAll(/[0-9a-f]+:([A-Za-z])[0-9a-f]+,/g),
    ].map(match => match[1]),
  ),
]

const TEXT_ROWS = [
  '1:I["/assets/table.js",["table"],"Table"]',
  '2:[{"id":"a1","name":"first"},{"id":"b2","name":"second"}]',
  '0:["$","$L1",null,{"rows":"$2"}]',
]

describe('flight embed', () => {
  it('embeds a text payload once, with no binary copy', () => {
    const payload = encoder.encode(`${TEXT_ROWS.join('\n')}\n`)
    const items = embed(splitInto(payload, 7))

    expect(items.every(item => item.type === 'line')).toBe(true)
    expect(items.map(item => (item.type === 'line' ? item.line : '')).sort()).toEqual(
      [...TEXT_ROWS].sort(),
    )
  })

  it('keeps a final row that has no trailing newline', () => {
    const items = embed([encoder.encode(TEXT_ROWS.join('\n'))])

    expect(items.every(item => item.type === 'line')).toBe(true)
    expect(items).toHaveLength(TEXT_ROWS.length)
  })

  it('keeps a text row with newlines and edge whitespace intact, without a binary copy', async () => {
    // A U+FEFF at the start of a text body must come through byte for byte.
    const text = '\uFEFF  leading\nmiddle </script> \u00FCn\u00EFcode \uD83D\uDE42\n trailing  \n'
    const body = encoder.encode(text)
    const payload = concat([
      encoder.encode('0:"$1"\n'),
      encoder.encode(`1:T${body.length.toString(16)},`),
      body,
      encoder.encode('2:"after"\n'),
    ])
    // Three-byte chunks split the four-byte emoji across pushes.
    const source = createLiveFlightSource()
    for (const chunk of splitInto(payload, 3)) source.consumeChunk(chunk)
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(payload)
  })

  it('keeps a large text row exact when it arrives in small chunks', async () => {
    const body = encoder.encode(Array.from({ length: 4000 }, (_, i) => `line ${i}\n`).join(''))
    const payload = concat([
      encoder.encode(`1:T${body.length.toString(16)},`),
      body,
      encoder.encode('0:"$1"\n'),
    ])
    const source = createLiveFlightSource()
    for (const chunk of splitInto(payload, 16)) source.consumeChunk(chunk)
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(
      concat([encoder.encode('0:"$1"\n'), payload.subarray(0, payload.length - 7)]),
    )
  })

  it('pushes a complete text row before the stream ends', () => {
    const body = encoder.encode('first\nsecond\n')
    const textRow = concat([encoder.encode(`1:T${body.length.toString(16)},`), body])
    const rootRow = encoder.encode('0:"$1"\n')
    const source = createLiveFlightSource()
    source.consumeChunk(rootRow)
    source.consumeChunk(textRow.subarray(0, 5))
    source.consumeChunk(textRow.subarray(5))
    const drained: string[] = []
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drained.push(item.line)
    }

    // No markStreamEnd here: both rows must be available as soon as they are complete.
    expect(drained).toEqual(['0:"$1"', `1:T${body.length.toString(16)},first\nsecond\n`])
  })

  it('keeps a text row whose newline runs into the next row exact', async () => {
    const body = encoder.encode('a\n\nb')
    const textRow = concat([encoder.encode(`1:T${body.length.toString(16)},`), body])
    const rootRow = encoder.encode('0:"$1"\n')
    const source = createLiveFlightSource()
    source.consumeChunk(concat([textRow, rootRow]))
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    // Rows are emitted in id order, so row 0 comes first; the text row is still exact.
    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(concat([rootRow, textRow]))
  })

  it('keeps every row of a stream id that repeats in one chunk, byte-exact', async () => {
    const payload = encoder.encode('0:"$1"\n1:R\n1:T3,abc1:C\n')
    const source = createLiveFlightSource()
    source.consumeChunk(payload)
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(payload)
  })

  it('pushes each row of a stream id as it arrives across drains, with no binary copy', () => {
    const source = createLiveFlightSource()
    const drained: FlightItem[] = []
    const drain = () => {
      for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) drained.push(item)
    }
    source.consumeChunk(encoder.encode('0:"$1"\n1:R\n'))
    drain()
    expect(drained).toEqual([
      { type: 'line', line: '0:"$1"', kind: 'row' },
      { type: 'line', line: '1:R', kind: 'row' },
    ])

    drained.length = 0
    source.consumeChunk(encoder.encode('1:T3,abc'))
    drain()
    expect(drained).toEqual([{ type: 'line', line: '1:T3,abc', kind: 'text' }])

    drained.length = 0
    source.consumeChunk(encoder.encode('1:C\n'))
    drain()
    expect(drained).toEqual([{ type: 'line', line: '1:C', kind: 'row' }])

    source.markStreamEnd()
    expect(source.tryDrainNext()).toBeNull()
  })

  it('keeps every ID-less hint row, byte-exact', async () => {
    const payload = encoder.encode('0:"$1"\n:HL"a"\n:HL"b"\n')
    const source = createLiveFlightSource()
    source.consumeChunk(payload)
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(payload)
  })

  it('drains a large batch of rows that share one stream id in linear time', () => {
    const rows = Array.from({ length: 100_000 }).fill('1:R')
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode(`0:"$1"\n${rows.join('\n')}\n`))
    source.markStreamEnd()
    const drained: string[] = []
    const started = performance.now()
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drained.push(item.line)
    }
    const elapsed = performance.now() - started

    expect(drained).toEqual(['0:"$1"', ...rows])
    expect(elapsed).toBeLessThan(2000)
  }, 60_000)

  it('drains a large batch of late rows in linear time', () => {
    const rows = Array.from({ length: 100_000 }).fill('0:R')
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode('0:"$1"\n1:R\n'))
    const taken: string[] = []
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') taken.push(item.line)
    }
    expect(taken).toEqual(['0:"$1"', '1:R'])

    source.consumeChunk(encoder.encode(`${rows.join('\n')}\n`))
    const drained: string[] = []
    const started = performance.now()
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drained.push(item.line)
    }
    const elapsed = performance.now() - started

    expect(drained).toEqual(rows)
    expect(elapsed).toBeLessThan(2000)
  }, 60_000)

  it('drains a large batch of ready rows with sparse ids in order and in linear time', () => {
    const ids = Array.from({ length: 50_000 }, (_, i) => (i + 1) * 2)
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode('0:"$1"\n'))
    // Rows arrive in reverse, so every id after the first is skipped over a gap.
    source.consumeChunk(
      encoder.encode(
        [...ids]
          .reverse()
          .map(id => `${id.toString(16)}:"x"\n`)
          .join(''),
      ),
    )
    const drained: string[] = []
    const started = performance.now()
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drained.push(item.line)
    }
    const elapsed = performance.now() - started

    expect(drained).toEqual(['0:"$1"', ...ids.map(id => `${id.toString(16)}:"x"`)])
    expect(elapsed).toBeLessThan(2000)
  }, 60_000)

  it('reads the binary row tags from the React-produced fixture', () => {
    expect(BINARY_ROW_TAGS).toEqual(
      expect.arrayContaining(['A', 'O', 'o', 'U', 'S', 's', 'L', 'l', 'G', 'g', 'M', 'm', 'V']),
    )
  })

  it.each(BINARY_ROW_TAGS)('falls back to binary for a %s row, keeping the exact bytes', tag => {
    const raw = new Uint8Array([0xff, 0x0a, 0x00, 0xc3, 0x28, 0x0a])
    const payload = concat([
      encoder.encode(`1:${tag}${raw.length.toString(16)},`),
      raw,
      encoder.encode(`0:"$${tag}1"\n`),
    ])
    const binary = embed([payload]).filter(isBinary)

    expect(binary).toHaveLength(1)
    expect(decodeB64(binary[0].b64)).toEqual(payload)
  })

  it.each(['x', 'Z'])(
    'falls back to binary for a %s row that React does not emit, so no binary tag is lost',
    tag => {
      const raw = new Uint8Array([0xff, 0x0a, 0x00, 0xc3, 0x28, 0x0a])
      const payload = concat([
        encoder.encode(`1:${tag}${raw.length.toString(16)},`),
        raw,
        encoder.encode(`0:"$${tag}1"\n`),
      ])
      const binary = embed([payload]).filter(isBinary)

      expect(binary).toHaveLength(1)
      expect(decodeB64(binary[0].b64)).toEqual(payload)
    },
  )

  it('falls back to one binary copy when the tail after a text row is neither a row nor a row prefix', () => {
    const body = encoder.encode('first\nsecond\n')
    const payload = concat([
      encoder.encode('0:"$1"\n'),
      encoder.encode(`1:T${body.length.toString(16)},`),
      body,
      encoder.encode('junk'),
    ])
    const binary = embed([payload]).filter(isBinary)

    expect(binary).toHaveLength(1)
    expect(decodeB64(binary[0].b64)).toEqual(payload)
  })

  it('pushes a text row the same at chunk size 1 as at chunk size 3, with no binary copy', () => {
    const body = encoder.encode('a\n b \nü\n')
    const payload = concat([
      encoder.encode('0:"$1"\n'),
      encoder.encode(`1:T${body.length.toString(16)},`),
      body,
    ])
    const threeByteItems = embed(splitInto(payload, 3))
    const byteItems = embed(splitInto(payload, 1))

    expect(byteItems).toEqual(threeByteItems)
    expect(byteItems.filter(isBinary)).toEqual([])
  })

  it('pushes a normal row with multibyte UTF-8 exact at chunk size 1, with no binary copy', async () => {
    const payload = encoder.encode('0:"$1"\n1:"café 株価"\n')
    const source = createLiveFlightSource()
    for (const chunk of splitInto(payload, 1)) source.consumeChunk(chunk)
    source.markStreamEnd()
    const { text: pushed, binary } = parsePushes(await source.collectAllRemainingText())

    expect(binary).toEqual([])
    expect(encoder.encode(pushed)).toEqual(payload)
  })

  it('drains a complete row past a gap in ids before the gap fills', () => {
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode('0:"$1"\n'))
    source.consumeChunk(encoder.encode('2:T3,abc'))
    const drainedBeforeGap: string[] = []
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drainedBeforeGap.push(item.line)
    }

    // Row 1 has not arrived, so row 2 must not wait for the stream to end.
    expect(drainedBeforeGap).toEqual(['0:"$1"', '2:T3,abc'])

    source.consumeChunk(encoder.encode('1:"late"\n'))
    const drainedLate: string[] = []
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drainedLate.push(item.line)
    }

    expect(drainedLate).toEqual(['1:"late"'])
  })

  it('synthesizes the root row when row 0 never arrives, even after later rows drained', async () => {
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode('2:"x"\n'))
    const drained: string[] = []
    for (let item = source.tryDrainNext(); item; item = source.tryDrainNext()) {
      if (item.type === 'line') drained.push(item.line)
    }
    source.markStreamEnd()
    const { text } = parsePushes(await source.collectAllRemainingText())

    expect(drained).toEqual(['2:"x"'])
    expect(text).toBe('0:"$2"\n')
  })

  it('escapes every < in a pushed text row, so no script body can close its script early', async () => {
    const body = encoder.encode('<!--\n<script>\n</script>\n')
    const rootRow = encoder.encode('0:"$1"\n')
    const payload = concat([rootRow, encoder.encode(`1:T${body.length.toString(16)},`), body])
    const source = createLiveFlightSource()
    source.consumeChunk(payload)
    source.markStreamEnd()
    const scripts = await source.collectAllRemainingText()
    const pushBodies = scripts.split('</script>').filter(Boolean)

    expect(pushBodies.length).toBeGreaterThan(0)
    for (const pushBody of pushBodies) {
      expect(pushBody.slice(pushBody.indexOf('.push('))).not.toContain('<')
    }
    expect(encoder.encode(parsePushes(scripts).text)).toEqual(payload)
  })

  it('warns once when a text row is cut off at stream end, without the debug flag', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    try {
      const body = encoder.encode('cut off here\nnever finished')
      const payload = concat([
        encoder.encode('0:"$1"\n'),
        encoder.encode(`1:T${body.length.toString(16)},`),
        body.subarray(0, 10),
      ])
      embed([payload])

      expect(warn).toHaveBeenCalledTimes(1)
      const message = String(warn.mock.calls[0][0])
      expect(message).toContain('text row')
      expect(message).toContain('row 1 ')
      expect(message).toContain(`declared ${body.length} bytes`)
      expect(message).toContain('received 10 bytes')
    } finally {
      warn.mockRestore()
    }
  })

  it('warns once when a text row is not valid UTF-8, and keeps the binary copy', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    try {
      const body = new Uint8Array([0x61, 0xff, 0x62, 0x0a])
      const payload = concat([
        encoder.encode('0:"$1"\n'),
        encoder.encode(`1:T${body.length.toString(16)},`),
        body,
      ])
      const binary = embed([payload]).filter(isBinary)

      expect(binary).toHaveLength(1)
      expect(decodeB64(binary[0].b64)).toEqual(payload)
      expect(warn).toHaveBeenCalledTimes(1)
    } finally {
      warn.mockRestore()
    }
  })

  it('warns once when a text page keeps the binary copy because its tail is not Flight', () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    try {
      const body = encoder.encode('first\nsecond\n')
      const payload = concat([
        encoder.encode('0:"$1"\n'),
        encoder.encode(`1:T${body.length.toString(16)},`),
        body,
        encoder.encode('junk'),
      ])
      const binary = embed([payload]).filter(isBinary)

      expect(binary).toHaveLength(1)
      expect(warn).toHaveBeenCalledTimes(1)
      expect(String(warn.mock.calls[0][0])).toContain('binary payload copy')
    } finally {
      warn.mockRestore()
    }
  })

  it('base64-encodes binary payloads larger than one encoding chunk', () => {
    const raw = Uint8Array.from({ length: 100_000 }, (_, i) => (i * 31) % 256)
    const payload = concat([
      encoder.encode(`1:o${raw.length.toString(16)},`),
      raw,
      encoder.encode('0:"$o1"\n'),
    ])
    const binary = embed(splitInto(payload, 4096)).filter(isBinary)

    expect(binary).toHaveLength(1)
    expect(decodeB64(binary[0].b64)).toEqual(payload)
  })

  it('embeds one binary copy when a text row and a typed array row share a stream', () => {
    const body = encoder.encode('a\nb\n')
    const textRow = concat([encoder.encode(`1:T${body.length.toString(16)},`), body])
    const raw = new Uint8Array([0xff, 0x0a, 0x00, 0xc3, 0x28, 0x0a])
    const rawRow = concat([encoder.encode(`2:o${raw.length.toString(16)},`), raw])
    const payload = concat([
      encoder.encode('0:"$1"\n'),
      textRow,
      rawRow,
      encoder.encode('3:"$o2"\n'),
    ])
    const binary = embed(splitInto(payload, 5)).filter(isBinary)

    expect(binary).toHaveLength(1)
    expect(decodeB64(binary[0].b64)).toEqual(payload)
  })

  it('wakes a pending drainNext when a text row completes', async () => {
    const body = encoder.encode('first\nsecond\n')
    const textRow = concat([encoder.encode(`1:T${body.length.toString(16)},`), body])
    const source = createLiveFlightSource()
    source.consumeChunk(encoder.encode('0:"$1"\n'))
    source.consumeChunk(textRow.subarray(0, textRow.length - 1))
    expect(await source.drainNext()).toEqual({ type: 'line', line: '0:"$1"', kind: 'row' })

    let resolved = false
    const pending = source.drainNext().then(item => {
      resolved = true
      return item
    })
    await new Promise<void>(resolve => {
      setTimeout(resolve, 0)
    })
    expect(resolved).toBe(false)

    source.consumeChunk(textRow.subarray(textRow.length - 1))
    expect(await pending).toEqual({
      type: 'line',
      line: `1:T${body.length.toString(16)},first\nsecond\n`,
      kind: 'text',
    })
  })

  it('restores a binary copy when the stream ends inside a text row', () => {
    const body = encoder.encode('first\nsecond\n')
    const textRow = concat([encoder.encode(`1:T${body.length.toString(16)},`), body])
    const payload = concat([encoder.encode('0:"$1"\n'), textRow.subarray(0, textRow.length - 6)])
    const binary = embed([payload]).filter(isBinary)

    expect(binary).toHaveLength(1)
    expect(decodeB64(binary[0].b64)).toEqual(payload)
  })

  it.each(['1:', '1:T'])(
    'restores a binary copy when the stream ends inside the header of a text row (%s)',
    header => {
      const payload = encoder.encode(`0:"$1"\n${header}`)
      const items = embed([payload])
      const binary = items.filter(isBinary)

      expect(items.some(item => item.type === 'line' && item.line === header)).toBe(false)
      expect(binary).toHaveLength(1)
      expect(decodeB64(binary[0].b64)).toEqual(payload)
    },
  )
})
