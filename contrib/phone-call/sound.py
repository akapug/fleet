"""Sound of a call: 48 kHz mono 16-bit frames of 20 ms on the page's side, Opus (the system's libopus) or G.711 on the wire. Standard library only."""
import array, ctypes, functools, math, operator

RATE, FRAME = 48000, 960                       # samples in 20 ms

def loud(pcm):
    """Loudness of 16-bit sound in dBFS."""
    a = array.array('h', pcm)
    return 10 * math.log10(max(math.sumprod(a, a) / max(1, len(a)), 1e-3) / 32768**2)

class Opus:
    def __init__(self):
        self.lib, e = ctypes.CDLL('libopus.so.0'), ctypes.c_int()
        self.lib.opus_encoder_create.restype = self.lib.opus_decoder_create.restype = ctypes.c_void_p
        self.enc = ctypes.c_void_p(self.lib.opus_encoder_create(RATE, 1, 2048, ctypes.byref(e)))   # 2048: speech
        bad = e.value or not self.enc
        self.dec = ctypes.c_void_p(self.lib.opus_decoder_create(RATE, 1, ctypes.byref(e)))
        if bad or e.value or not self.dec:
            raise OSError('no opus')
        self.out, self.pcm = ctypes.create_string_buffer(1500), (ctypes.c_int16 * 5760)()
    def encode(self, pcm):
        n = self.lib.opus_encode(self.enc, pcm, FRAME, self.out, 1500)
        return self.out.raw[:max(n, 0)]
    def decode(self, data):                    # b'': a lost packet, made up from what came before
        n = self.lib.opus_decode(self.dec, data or None, len(data), self.pcm, FRAME if not data else 5760, 0)
        return ctypes.string_at(self.pcm, 2 * n) if n > 0 else b''
    def close(self):
        self.lib.opus_encoder_destroy(self.enc)
        self.lib.opus_decoder_destroy(self.dec)

TAPS = 96                                      # low pass at 3.6 kHz between 8 and 48 kHz
_h = [math.sin(2 * math.pi * 3600 / RATE * t) / (math.pi * t) * (.5 + .5 * math.cos(2 * math.pi * t / TAPS))
      for t in (i - (TAPS - 1) / 2 for i in range(TAPS))]
LOW = [x / sum(_h) for x in _h]
clip = lambda x: max(-32768, min(32767, int(x)))

def _ulaw(byte):
    b = ~byte & 255
    v = (((b & 15) << 3) + 132 << (b >> 4 & 7)) - 132
    return -v if b & 128 else v

def _alaw(byte):
    b = byte ^ 0x55
    e, m = b >> 4 & 7, (b & 15) << 4
    v = m + 8 if e == 0 else m + 264 << e - 1
    return v if b & 128 else -v

@functools.cache                               # a caller may change the codec as often as he likes
def _tables(law):
    table = [(_ulaw if law == 'pcmu' else _alaw)(i) for i in range(256)]
    order = sorted((v, i) for i, v in enumerate(table))
    code, k = bytearray(65536), 0              # nearest code for each 16-bit value
    for v in range(-32768, 32768):
        while k < 255 and abs(order[k + 1][0] - v) <= abs(order[k][0] - v):
            k += 1
        code[v & 65535] = order[k][1]
    return table, code

class G711:
    def __init__(self, law):
        self.table, self.code = _tables(law)
        self.down, self.up = [0] * TAPS, [0] * (TAPS // 6)
    def encode(self, pcm):
        x = self.down + list(array.array('h', pcm))
        self.down = x[-TAPS:]
        return bytes(self.code[clip(sum(map(operator.mul, LOW, x[i:i + TAPS]))) & 65535] for i in range(6, len(x) - TAPS + 1, 6))
    def decode(self, data):
        x = self.up + [self.table[b] for b in (data or b'\xff' * 160)]
        n = TAPS // 6
        self.up = x[-n:]
        phases = [[6 * c for c in LOW[p::6]][::-1] for p in range(6)]
        return array.array('h', [clip(sum(map(operator.mul, phases[p], x[i - n + 1:i + 1]))) for i in range(n, len(x)) for p in range(6)]).tobytes()
    def close(self):
        pass

_HANN = [.5 - .5 * math.cos(2 * math.pi * (i + .5) / 160) for i in range(160)]       # 20 ms at 8 kHz
_TONES = [[w * f(math.pi * hz * i / 4000) for i, w in enumerate(_HANN)] for hz in (200, 320, 450, 600, 770, 960, 1180, 1430, 1700, 2000, 2350, 2750) for f in (math.cos, math.sin)]
FAINT, FALL = -65, 3                             # dB: nothing in a part of the voice's range; how much a room lets a sound fall in 20 ms

def bands(pcm):
    """Loudness of six parts of the voice's range in one frame."""
    a = array.array('h', pcm)
    a = list(map(operator.add, map(operator.add, a[0::6], a[2::6]), a[4::6]))
    p = [math.sumprod(a, t)**2 for t in _TONES]
    return [max(FAINT, 10 * math.log10(sum(p[4 * b:4 * b + 4]) / (28800 * 32768**2) + 1e-9)) for b in range(6)]

class Leak:
    """Her voice as his phone gives it back: as late, and as much weaker in each part of the range, all through a call. Both are learned from the course of
    the two sounds, never from his being quieter. While nothing is learned nothing is hers; only a first sound right behind her first one waits for a verdict."""
    LAGS, PAST, VERDICT = 44, 40, 16           # frames: how late it may be, how many are compared, and how many the first verdict takes
    ALIKE, MORE = .28, (12, 7)                 # the share of its course that may stay unexplained; dB above her leak in one part, or in two, that only he can be
    def __init__(self):
        self.hers, self.his = [], []           # her frames by number, with the room's fall; his last ones: number, the same, loudness
        self.start, self.last, self.since = 10**9, -99, -99     # her first and her last frame with sound, and his first
        self.lag, self.gain, self.new, self.best, self.seen, self.turn = 0, None, True, (9, 0, None), (0, 0, -99), 0
        self.over = self.free = self.missed = 0

    def plays(self, pcm):
        n = len(self.hers)
        if loud(pcm) > -45:
            self.start, self.last = n if n - self.last > 25 else self.start, n
        self.hers.append(self.fallen(bands(pcm), self.hers[-1:]))

    def fallen(self, now, before):
        return [max(a, b - FALL) for a, b in zip(now, *before)] if before else now

    def fit(self, lag, frames):
        """-> how much of what he has is not her course at that lag, the lag, and how much weaker each part is."""
        pairs, off, course, gain = [(self.hers[at - lag], y) for at, y, _ in frames if 0 <= at - lag < len(self.hers)], 0, 0, []
        for x, y in zip(*(zip(*side) for side in zip(*pairs))):
            top, low = max(x), min(y)          # low: his room, below which her sound is lost
            near = [b - a for a, b in zip(x, y) if a > top - 15]
            gain.append(sum(near) / len(near))
            due = [max(a + gain[-1], low) for a in x]
            mean = sum(due) / len(due)
            off, course = off + sum((b - d)**2 for b, d in zip(y, due)), course + sum((d - mean)**2 for d in due)
        return (off / course if course > 40 * len(pairs) else 9), lag, gain

    def learn(self, frames, lags, times):
        """The best of these lags; at the end of a round (times) it counts, when it was seen so often, each time in other sound."""
        self.best = min([self.best, *(self.fit(lag, frames) for lag in lags)], key=lambda f: f[0])
        if not times:
            return
        (share, lag, gain), self.best, (was, often, when), at = self.best, (9, 0, None), self.seen, frames[-1][0]
        if share < self.ALIKE:
            often, when = (often, when) if abs(lag - was) < 2 and at - when < 150 else (0, -99)
            self.seen = lag, often, when = (lag, often + 1, at) if at - when >= self.PAST // 2 else (lag, often, when)
            if often >= times or self.lag and abs(lag - self.lag) < 2:
                self.lag, self.gain, self.missed = lag, gain, 0

    def hears(self, pcm, at):
        """Is this frame of his, number at of hers, her own voice? None: not known yet."""
        now, level = bands(pcm), loud(pcm)
        if level > -50 and all(l < -50 for _, _, l in self.his[-25:]):
            self.since = at
        self.his = self.his[1 - self.PAST:] + [(at, self.fallen(now, [y for _, y, _ in self.his[-1:]]), level)]
        if sum(l > -50 for _, _, l in self.his) > 12 and at - self.last < self.LAGS:
            self.turn = (self.turn + 4) % self.LAGS
            self.learn(self.his[::2], range(self.turn + 1, self.turn + 5), 0 if self.turn else 3)
        wait, long = self.since - self.start, at - self.since
        if self.new and not self.lag and wait >= 0 and long <= self.VERDICT:
            if wait <= self.LAGS and long < self.VERDICT:
                return None
            self.new = False                   # she spoke, and nothing came back; or this is it
            if wait <= self.LAGS:
                self.best = 9, 0, None
                self.learn(self.his[-self.VERDICT - 5:], range(max(1, wait - 8), wait + 3), 1)
        near = self.hers[max(0, at - self.lag - 1):at - self.lag + 2] if self.lag else ()
        due = [max(FAINT, max(x) + g) for x, g in zip(zip(*near), self.gain)] if near else [FAINT] * 6
        *_, two, one = sorted(y - d for y, d in zip(now, due))
        self.over = self.over + 1 if one > self.MORE[0] or two > self.MORE[1] else 0
        self.free = 15 if self.over > 1 else max(0, self.free - 1)
        self.missed += max(due) > -45 and all(y < d - 10 for y, d in zip(now, due) if d > -50)     # loud here, and not there
        if self.missed > 40:
            self.lag = 0                       # his phone takes her out by now
        return level > -50 and max(due) > FAINT and not self.free

def codec(name):
    return Opus() if name == 'opus' else G711(name)
