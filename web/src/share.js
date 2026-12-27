// A whole session as a line of text: seed, bugs, and everything the visitor did, with the time it was done.
const squeeze = async (stream, bytes) => new Uint8Array(await new Response(new Blob([bytes]).stream().pipeThrough(stream)).arrayBuffer());
const toText = bytes => btoa(Array.from(bytes, b => String.fromCharCode(b)).join('')).replaceAll('+', '-').replaceAll('/', '_').replace(/=+$/, '');
const fromText = text => Uint8Array.from(atob(text.replaceAll('-', '+').replaceAll('_', '/')), c => c.charCodeAt(0));

/** `history`: { scenario, end }. */
export async function pack(history) {
  return `KZ1.${toText(await squeeze(new CompressionStream('deflate-raw'), new TextEncoder().encode(JSON.stringify(history))))}`;
}

/** Finds the code in whatever was pasted. Throws with a sentence for people. */
export async function unpack(text) {
  const [, rest] = text.split(/KZ1\.(.*)/s);
  if (!rest) throw new Error('There is no history in this text. It starts with KZ1.');
  // Mail programs break long lines, and people write after the code: take as many words as make sense.
  const words = rest.split(/\s+/).slice(0, 400);
  let history = null;
  for (let n = words.length; n && !history; n--) {
    try {
      history = JSON.parse(new TextDecoder().decode(await squeeze(new DecompressionStream('deflate-raw'), fromText(words.slice(0, n).join('')))));
    } catch { /* one word less */ }
  }
  if (!history) throw new Error('Part of the text is missing. Copy all of it and try again.');
  if (!Array.isArray(history.scenario?.ops) || !(history.end >= 0)) throw new Error('This is not a history of this page.');
  return history;
}

/** Copies, also where the clipboard is out of bounds. `field` holds the text and is left selected. */
export async function copy(field) {
  field.focus();
  field.select();
  try {
    await navigator.clipboard.writeText(field.value);
    return true;
  } catch {
    try { return document.execCommand('copy'); } catch { return false; }
  }
}
