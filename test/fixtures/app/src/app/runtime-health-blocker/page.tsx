import type { PageProps } from 'rari'

function occupyRuntime(milliseconds: number) {
  const deadline = Date.now() + milliseconds
  while (Date.now() < deadline) {
    // Keep the single JS runtime occupied while the health probe runs.
  }
}

export default function RuntimeHealthBlockerPage({ searchParams }: PageProps) {
  if (String(searchParams.block) === '1') {
    occupyRuntime(Number(searchParams.hold ?? 2_000))
  }

  return (
    <main>
      <h1>Runtime executor blocker</h1>
    </main>
  )
}
