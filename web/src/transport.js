// The way into the wasm lab: JSON text in, JSON text out. The lab runs in a worker, so that no replay and no hunt can
// hold up the page; where workers are not allowed it runs here, and everything else stays the same.

/** Gives a function text -> text over an instance of the lab. Also runs inside the worker, so it leans on nothing. */
export function caller({ memory, kz_alloc, kz_free, kz_call }) {
  const encoder = new TextEncoder(), decoder = new TextDecoder();
  return text => {
    const bytes = encoder.encode(text), at = kz_alloc(bytes.length);
    new Uint8Array(memory.buffer, at, bytes.length).set(bytes);
    const reply = BigInt.asUintN(64, kz_call(at, bytes.length));
    kz_free(at, bytes.length);
    const out = Number(reply >> 32n), length = Number(reply & 0xffffffffn);
    const answer = decoder.decode(new Uint8Array(memory.buffer, out, length));
    kz_free(out, length);
    return answer;
  };
}

/** The first message brings the lab, every other one a list of calls. Answers in the same order. */
function serve(caller) {
  let call;
  onmessage = async ({ data }) => {
    try {
      if (Array.isArray(data)) return void postMessage({ replies: data.map(call) });
      call = caller((await WebAssembly.instantiate(data, {})).instance.exports);
      postMessage({});
    } catch (why) {
      postMessage({ failed: String(why) });
    }
  };
}

function inWorker(wasm) {
  const url = URL.createObjectURL(new Blob([`(${serve})(${caller});`], { type: 'text/javascript' })), worker = new Worker(url), waiting = [];
  const send = message => new Promise((done, fail) => {
    waiting.push({ done, fail });
    worker.postMessage(message);
  });
  worker.onmessage = ({ data }) => {
    const { done, fail } = waiting.shift();
    'failed' in data ? fail(new Error(data.failed)) : done(data.replies);
  };
  const ready = send(wasm), late = new Promise((_, fail) => {
    worker.onerror = e => fail(new Error(e.message || 'no worker'));
    setTimeout(fail, 8000, new Error('the worker does not start'));
  });
  return Promise.race([ready, late]).then(() => send, why => {
    worker.terminate();
    throw why;
  }).finally(() => URL.revokeObjectURL(url));
}

async function unpacked() {
  const packed = Uint8Array.from(atob(document.getElementById('lab-wasm').textContent), c => c.charCodeAt(0));
  return new Uint8Array(await new Response(new Blob([packed]).stream().pipeThrough(new DecompressionStream('deflate-raw'))).arrayBuffer());
}

/** Gives a function: a list of calls -> a promise of the list of replies. */
export async function connect() {
  const wasm = await unpacked();
  try {
    return await inWorker(wasm);
  } catch (why) {
    console.info(`The lab runs on the page's own thread: ${why.message}`);
    const call = caller((await WebAssembly.instantiate(wasm, {})).instance.exports);
    return async calls => calls.map(call);
  }
}
