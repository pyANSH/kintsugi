// Three small sounds, made on the spot. Off until somebody asks for them.
let audio = null;

export const sound = {
  on: false,
  /** Has to be called from a click. */
  toggle() {
    this.on = !this.on;
    if (this.on) {
      try {
        audio ??= new AudioContext();
        audio.resume();
      } catch {
        this.on = false;
      }
    }
    return this.on;
  },
  play(name) {
    if (this.on && audio?.state === 'running') SOUNDS[name]?.();
  },
};

function noise(seconds, shape) {
  const n = Math.floor(audio.sampleRate * seconds), buffer = audio.createBuffer(1, n, audio.sampleRate), data = buffer.getChannelData(0);
  for (let i = 0; i < n; i++) data[i] = (Math.random() * 2 - 1) * shape(i / n, i / audio.sampleRate);
  return Object.assign(audio.createBufferSource(), { buffer });
}
function through(source, type, frequency, q, volume, at = audio.currentTime) {
  const filter = Object.assign(audio.createBiquadFilter(), { type }), gain = audio.createGain();
  filter.frequency.value = frequency;
  filter.Q.value = q;
  gain.gain.value = volume;
  source.connect(filter).connect(gain).connect(audio.destination);
  source.start(at);
}
function ring(frequency, at, seconds, volume) {
  const tone = audio.createOscillator(), gain = audio.createGain();
  tone.frequency.value = frequency;
  gain.gain.setValueAtTime(0.0001, at);
  gain.gain.exponentialRampToValueAtTime(volume, at + 0.012);
  gain.gain.exponentialRampToValueAtTime(0.0001, at + seconds);
  tone.connect(gain).connect(audio.destination);
  tone.start(at);
  tone.stop(at + seconds);
}

const SOUNDS = {
  crack: () => through(noise(0.03, t => (1 - t) ** 3), 'highpass', 2600, 0.8, 0.5),
  burst() {
    through(noise(0.16, t => (1 - t) ** 5), 'bandpass', 2300, 1.1, 0.9);
    // Pieces coming down.
    for (let i = 0; i < 7; i++) {
      const at = audio.currentTime + 0.22 + Math.random() * 0.5;
      through(noise(0.05, t => (1 - t) ** 6), 'bandpass', 2800 + Math.random() * 3200, 9, 0.35 + Math.random() * 0.3, at);
      ring(2100 + Math.random() * 2400, at, 0.07, 0.02);
    }
  },
  tear: () => through(noise(0.55, (t, s) => Math.sin(Math.PI * t) * (0.45 + 0.55 * Math.abs(Math.sin(s * 210 + Math.sin(s * 61) * 3)))), 'bandpass', 1700, 0.7, 0.35),
  gold() {
    const at = audio.currentTime;
    ring(1046.5, at, 2.2, 0.03);
    ring(1568, at + 0.09, 1.9, 0.018);
    ring(2794, at + 0.16, 1.2, 0.007);
  },
};
