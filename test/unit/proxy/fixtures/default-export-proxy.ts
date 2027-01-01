export default function proxy() {
  return new Response('Forbidden', { status: 403 })
}
