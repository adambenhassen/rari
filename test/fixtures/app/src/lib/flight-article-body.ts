/**
 * Article body for the text-row hydration check. It is over 1024 characters, the length from which
 * React Flight sends a string prop as a length-prefixed text row (`T`). It has newlines, leading and
 * trailing whitespace, a closing script tag and multibyte characters.
 */
const PARAGRAPH = [
  'Shares of the café chain rose 3.2% after earnings beat estimates, ',
  'closing at 株価 ¥1,200. The bell rang </script> early.\n',
].join('')

export const ARTICLE_BODY = [
  '\n   Opening line with leading whitespace.\n',
  // An HTML comment opener and a script opener on their own lines: with `<` left unescaped in the
  // pushed JSON, a later `</script>` would not close its script in the parser.
  '<!-- embed marker\n',
  '<script>\n',
  PARAGRAPH.repeat(12),
  'Closing line with trailing whitespace.   \n\n',
].join('')
