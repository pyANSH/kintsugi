// Small signs, as if drawn with a brush. Lines take the colour of the text around them.
const drawn = path => `<svg viewBox="0 0 30 24" aria-hidden="true">${path}</svg>`;
export const CUT = drawn('<path d="M3.5 5.5c2.5-.6 5.5-.4 8 .1l-1.6 4 2.2 2.6-2.6 6.8c-2 .3-4 .2-6 0C2.8 14.7 2.9 9.5 3.5 5.5ZM16 5.7c3.5-.7 7-.6 10.5-.2.7 4.5.6 9-.1 13.5-4 .5-8 .5-12 0l2.7-6.7-2.3-2.7Z"/>');
export const JOIN = drawn('<path d="M3.5 5.5c7.5-.7 15.5-.7 23 0 .7 4.5.6 9-.1 13.5-7.6.6-15.2.6-22.8 0-.7-4.5-.8-9-.1-13.5ZM15.5 5.2l-2 4.4 2.6 2.7-2.5 6.6"/>');
export const FREEZE = drawn('<path d="M15 2.5c.2 6.3.1 12.7-.1 19M6.7 7.2c5.6 3 11 6.3 16.5 9.5M23.3 7c-5.5 3.3-11.1 6.5-16.7 9.7M12.3 4.5 15 6.7l2.8-2.3M12.3 19.7l2.7-2.3 2.8 2.2"/>');
export const SEND = drawn('<path d="M3 12.3c3-.5 5.8-.4 8.6 0M11.7 12.2c.3-3.3 2.4-5.2 5.4-5.1 3 .1 5 2.2 5 5.1 0 3-2.1 5-5.1 5s-5.1-2-5.3-5ZM22.3 12c1.7-.3 3.3-.3 5 0M24.9 9.3l2.7 2.7-2.7 2.9"/>');
export const BUGS_ICON = drawn('<path d="M4 9.5c7.3-.9 14.7-.9 22 0-.6 6.8-4.7 11-11 11S4.6 16.3 4 9.5ZM16.5 9.3l-2.8 3.9 3.3 2.1-2 5M11.6 20.3c2.2.7 4.6.7 6.8 0M9 5.4l1.3-2M20 5.6l1.5-1.9"/>');

const plain = path => `<svg viewBox="0 0 20 20" aria-hidden="true">${path}</svg>`;
export const PAUSE = plain('<path d="M4.5 3h3.6v14H4.5zM11.9 3h3.6v14h-3.6z"/>');
export const PLAY = plain('<path d="M5 2.6 17 10 5 17.4z"/>');
const speaker = more => `<svg viewBox="0 0 20 20" class="lines" aria-hidden="true"><path d="M3 7.5h3l4.2-3.7v12.4L6 12.5H3Z"/>${more}</svg>`;
export const SOUND_ON = speaker('<path d="M13 7.3c1.4 1.6 1.4 3.8 0 5.4M15.4 5c2.6 3 2.6 7 0 10"/>');
export const SOUND_OFF = speaker('<path d="m13.5 8 4 4M17.5 8l-4 4"/>');
