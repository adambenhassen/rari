export function getData() {
  return { props: { marker: `private-render-${crypto.randomUUID()}` } }
}

export default function PrivatePage({ marker }: Readonly<{ marker: string }>) {
  return <p>{marker}</p>
}
