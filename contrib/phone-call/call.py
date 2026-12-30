#!/usr/bin/env python3
"""One phone call with the voice front, as a program of its own: the console starts it for a call it has let in, and it ends with the call.

File 3 is the connection of the calling app (SIP over TCP). File 4 is a pipe with one line of JSON: the key of this call and where to use it.
The key goes to page.mjs by a pipe, and into no argument, environment, file or log. SIGTERM: hang up and end within 2 s. See README.md."""
import collections, ctypes, heapq, json, os, random, re, select, signal, socket, struct, subprocess, sys, time

HERE = os.path.dirname(os.path.realpath(__file__))    # the page may read no link on the way to its script
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import sound

HEAD_MOST, BODY_MOST = 16384, 65536       # bytes of one message
FIRST_S, DEAD_S, SILENT_S = 15, 45, 2     # the call must be answered within; it ends without a sound packet for; she begins without one after
LONE_S = 10                               # in place of DEAD_S once the connection is gone: his sound stopping is all that tells a hang-up
WAITING = 1 << 20                         # bytes kept for a reader that does not take them: his app, or the page
ROUND, PACKET, KEPT = 64, 1500, 50        # sound packets read in one go, the longest one's sound, and frames of his sound kept at most
AHEAD, FAR = 3, 10                        # frames of his sound kept before they are used: with even packets, and at most
HOLE_S, AGAIN_S, LOUD = 1.5, 30, -42      # his sound lost this long is told, this often at most while he said nothing; louder than that he speaks
REST_S = 4                                # the rest of a sentence that the hole cut, at most: in a loud street no pause is heard
NUMBERS = 'one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen'.split()
CODECS = {'opus': 48000, 'pcmu': 8000, 'pcma': 8000}
STATIC = {0: 'PCMU/8000', 8: 'PCMA/8000'}
SHORT = {'v': 'via', 'f': 'from', 't': 'to', 'i': 'call-id', 'm': 'contact', 'l': 'content-length', 'c': 'content-type'}
SILENCE = bytes(2 * sound.FRAME)

def log(text):
    """Times and numbers, never words and never what a message said."""
    try:
        print(time.strftime('%H:%M:%S') + '.%03d phone call: ' % (time.time() % 1 * 1000) + text, file=sys.stderr, flush=True)
    except OSError:
        pass

# A fault nothing catches: its kind alone here too, for the trace would print the text of the error.
sys.excepthook = lambda kind, *_: log('ends by a fault of kind ' + kind.__name__)

def get(heads, name):
    return next((v for n, v in heads if n == name), '')

class Frames:
    """SIP messages out of a stream of bytes, each by its Content-Length. ValueError: it is no SIP, or too much of it."""
    def __init__(self):
        self.buf = b''

    def feed(self, chunk):
        self.buf, out = self.buf + chunk, []
        while True:
            self.buf = self.buf.lstrip(b'\r\n')      # keep-alives between messages
            end = self.buf.find(b'\r\n\r\n')
            if end > HEAD_MOST or end < 0 and len(self.buf) > HEAD_MOST:
                raise ValueError('head too long')
            if end < 0:
                return out
            first, *lines = re.sub(r'\r\n[ \t]+', ' ', self.buf[:end].decode('utf-8', 'replace')).split('\r\n')
            if not re.fullmatch(r'SIP/2\.0 \d{3} .*|[A-Z]+ \S+ SIP/2\.0', first):
                raise ValueError('no SIP')
            heads = []
            for line in lines:
                name, _, value = line.partition(':')
                name = name.strip().lower()
                heads.append((SHORT.get(name, name), value.strip()))
            size = {v for n, v in heads if n == 'content-length'}
            if len(size) != 1 or not re.fullmatch('[0-9]{1,6}', size := size.pop()) or int(size) > BODY_MOST:
                raise ValueError('no usable length')
            if not all(get(heads, n) for n in ('via', 'from', 'to', 'call-id')) or not re.fullmatch(r'\d{1,10} [A-Z]+', get(heads, 'cseq')):
                raise ValueError('a head is missing')
            stop = end + 4 + int(size)
            if len(self.buf) < stop:
                return out
            out.append((first.split(' ', 2), heads, self.buf[end + 4:stop].decode('utf-8', 'replace')))
            self.buf = self.buf[stop:]

def offer(body):
    """The first codec we know in the first audio line, or None."""
    session, *media = re.split(r'(?m)^(?=m=)', body.replace('\r', ''))
    for i, block in enumerate(media):
        m = re.match(r'm=audio (\d{1,5}) (RTP/AVPF?) (.+)', block)
        if not m or not 0 < int(m[1]) < 65536:
            continue
        maps, fmtp = (dict(re.findall(r'(?m)^a=%s:(\d+) (.*)$' % a, block)) for a in ('rtpmap', 'fmtp'))
        for pt in re.findall(r'\b\d{1,3}\b', m[3]):
            name = (maps.get(pt) or STATIC.get(int(pt), '')).strip()
            codec = name.split('/')[0].lower()
            if codec in CODECS and int(pt) < 128:
                way = re.findall(r'(?m)^a=(sendrecv|sendonly|recvonly|inactive)', block) or re.findall(r'(?m)^a=(sendrecv|sendonly|recvonly|inactive)', session) or ['sendrecv']
                return dict(pt=int(pt), name=name, codec=codec, port=int(m[1]), fmtp=fmtp.get(pt), proto=m[2], index=i, lines=[b.split('\n')[0] for b in media], way=way[0])
    return None

class Media:
    """The sound of the call: one UDP implementation of the private network's own device, for the packets of one address."""
    def __init__(self, me, peer):
        self.me, self.peer, self.codec, self.coder = me, peer, None, None
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        # No tie, no sound: the address alone does not say which way a packet came.
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, b'lo' if me.startswith('127.') and peer.startswith('127.') else b'tailscale0')
        self.sock.bind((me, 0))
        self.sock.setblocking(False)
        self.port, self.to = self.sock.getsockname()[1], None
        self.ssrc, self.seq, self.ts = random.getrandbits(32), random.getrandbits(16), random.getrandbits(32)
        self.version, self.last_in, self.arrived, self.first = 0, None, None, None
        self.his, self.run, self.hers, self.leak = collections.deque(), False, collections.deque(), sound.Leak()      # his: [sound, is it hers]
        self.came, self.ahead = collections.deque(maxlen=200), AHEAD       # of his last packets: our frame when it came, less its number by his clock
        self.sent = self.lost = self.gaps = self.own = self.strange = self.late = 0
        self.voiced, self.over_gap, self.hole, self.said = 0, False, None, -AGAIN_S      # when he last spoke; she spoke while no packet came; a hole to be told

    def take(self, codec):
        if self.coder and self.codec['codec'] != codec['codec']:
            self.coder.close()
            self.coder = None
        self.coder = self.coder or sound.codec(codec['codec'])
        self.codec, self.to = codec, (self.peer, codec['port'])

    def sdp(self):
        c, self.version = self.codec, self.version + 1
        out = ['v=0', 'o=- %d %d IN IP4 %s' % (self.ssrc, self.version, self.me), 's=-', 'c=IN IP4 ' + self.me, 't=0 0']
        for i, line in enumerate(c['lines']):
            if i != c['index']:               # every offered media line is answered; the others with port 0
                kind, _, rest = line.partition(' ')
                out.append(kind + ' 0 ' + rest.partition(' ')[2])
                continue
            out += ['m=audio %d %s %d' % (self.port, c['proto'], c['pt']), 'a=rtpmap:%d %s' % (c['pt'], c['name'])]
            out += ['a=fmtp:%d %s' % (c['pt'], c['fmtp'])] if c['fmtp'] else []
            out += ['a=ptime:20', 'a=' + {'sendonly': 'recvonly', 'recvonly': 'sendonly', 'inactive': 'inactive'}.get(c['way'], 'sendrecv')]
        return '\r\n'.join(out) + '\r\n'

    def read(self):
        for _ in range(ROUND):                # then the rest of the call has its turn, however much comes
            try:
                data, addr = self.sock.recvfrom(4096)
            except OSError:
                return
            if addr[0] != self.peer:
                self.strange += 1
            elif len(data) >= 12 and data[0] >> 6 == 2 and not 192 <= data[1] <= 223:       # not RTCP
                self.packet(data, addr)

    def packet(self, data, addr):
        first, second, seq, stamp, ssrc = struct.unpack('!BBHII', data[:12])
        at = 12 + 4 * (first & 15)
        if first & 16:
            at += 4 + 4 * int.from_bytes(data[at + 2:at + 4], 'big')
        stop, now = len(data) - (data[-1] if first & 32 else 0), time.monotonic()
        if at > stop:
            return
        self.first = self.first or now
        away = now - (self.arrived or now)
        self.gaps += self.arrived is not None and now - self.arrived > 0.3
        self.arrived = now
        same = self.last_in and self.last_in[0] == ssrc
        step = (seq - self.last_in[1] + 32768) % 65536 - 32768 if same else 1
        if -100 < step <= 0:
            return                            # twice, or too late to be used
        self.last_in = (ssrc, seq)
        if away >= HOLE_S and step > 50 * HOLE_S:      # the numbers ran on without us: sound of his is lost, not only unsent
            self.hole = dict(s=round(min(away, (step - 1) / 50)), at=now, quiet=0, she=self.over_gap, spoke=self.broke(now - away))
        self.over_gap = False
        if second & 127 != self.codec['pt'] or not 0 < stop - at <= PACKET:
            return                            # telephone-event and the like
        self.to = addr                        # his box may have given the way another port
        if len(self.his) >= KEPT:
            return
        number = stamp // (CODECS[self.codec['codec']] // 50)
        came = len(self.leak.hers) - number
        if self.came and abs(came - self.came[-1]) > 250:
            self.came.clear()                 # his clock began anew
        self.came.append(came)
        soonest, *_ = order = sorted(self.came)
        self.ahead = min(FAR, max(AHEAD, 2 + order[-1 - len(order) // 50] - soonest))
        if 1 < step < 6:
            self.lost += step - 1
            for i in range(1 - step, 0):
                self.keep(self.coder.decode(b''), number + soonest + i)
        self.keep(self.coder.decode(data[at:stop]), number + soonest)

    def keep(self, pcm, number):
        for i in range(0, len(pcm), len(SILENCE)):
            part = pcm[i:i + len(SILENCE)].ljust(len(SILENCE), b'\0')
            hers = self.leak.hears(part, number + i // len(SILENCE))
            self.his.append([part, hers])
            if hers is not None:              # what waited for this has its verdict; and he began to speak a little before it was plain
                for one in self.his:
                    one[1] = bool(self.leak.lag if one[1] is None else one[1] and not self.leak.free)

    def mic(self):
        """20 ms of what he says; between packets the faint noise of an open microphone (all zeros mean to the page that it was taken away)."""
        room = [level for _, _, level in self.leak.his] or [-99]
        calm = min(-40, max(room)) if max(room) - min(room) < 6 else -50        # that quiet it is his room, not he: louder rooms only while he says nothing
        while len(self.his) > self.ahead + 1 and sound.loud(self.his[0][0]) < calm:
            self.his.popleft()
        self.run = bool(self.his) and (self.run or len(self.his) >= self.ahead)
        wait = self.run and (self.his[0][1] is None or AHEAD < self.ahead > len(self.his) and sound.loud(self.his[0][0]) < calm)
        pcm, hers = self.his.popleft() if self.run and not wait else (SILENCE, False)
        if hers:
            self.own, pcm = self.own + 1, SILENCE
        if sound.loud(pcm) > LOUD:
            self.voiced = time.monotonic()
        return pcm if sound.loud(pcm) > -85 else struct.pack('<%dh' % sound.FRAME, *(random.randrange(-12, 13) for _ in range(sound.FRAME)))

    def broke(self, at):
        """The packets stopped at this time while he was speaking."""
        return at - self.voiced < 1.2

    def told(self):
        """One frame of his after a hole, never given to the page: the rest of a cut sentence. -> what the page is told, once he pauses."""
        loud, h, now = sound.loud(self.mic()) > LOUD, self.hole, time.monotonic()
        h['quiet'], h['spoke'] = 0 if loud else h['quiet'] + 1, h['spoke'] or loud
        if h['quiet'] < 25 and now - h['at'] < REST_S:
            return None
        n, self.hole, say = h['s'], None, ''
        if now - self.said >= (REST_S if h['spoke'] else AGAIN_S):      # words of his that are lost are always asked for
            word = NUMBERS[n - 1] if n < 20 else ('twenty', 'thirty', 'forty', 'fifty')[min(n // 10, 5) - 2] + ('-' + NUMBERS[n % 10 - 1] if n % 10 else '')
            self.said, say = now, 'The line was gone for %s seconds. Please say that again.' % word
        return dict(say=say, she=h['she'], spoke=h['spoke'])

    def play(self):
        """20 ms of hers to the app, or silence."""
        pcm = self.hers.popleft() if self.hers else SILENCE
        self.leak.plays(pcm)
        self.over_gap |= pcm is not SILENCE and time.monotonic() - (self.arrived or 0) > 0.3
        data = self.coder.encode(pcm)
        self.seq, self.ts = (self.seq + 1) % 65536, (self.ts + CODECS[self.codec['codec']] // 50) % 2**32
        if self.codec['way'] in ('sendonly', 'inactive'):
            return                            # held
        try:
            self.sock.sendto(struct.pack('!BBHII', 128, self.codec['pt'] | (0 if self.sent else 128), self.seq, self.ts, self.ssrc) + data, self.to)
        except OSError:
            pass
        self.sent += 1

def program(name):
    """The first program of that name on the path, never a script in front of it: that one needs an environment and files, and here it gets neither."""
    for place in os.get_exec_path():
        at = os.path.join(place, name)
        if os.access(at, os.X_OK) and os.path.isfile(at):
            with open(at, 'rb') as f:
                if f.read(2) != b'#!':
                    return at
    raise FileNotFoundError(name)

def node_version(node):
    out = subprocess.run([node, '--version'], env={}, capture_output=True, text=True, timeout=5).stdout
    return tuple(int(n) for n in out[1:].split('.')[:2])

def lacks():
    """The first thing a call needs that this computer has not, in words; '': nothing. Asked by the console when it starts."""
    if sys.platform != 'linux':
        return 'Linux'
    if sys.version_info < (3, 12):
        return 'python3 3.12 or later (this one is %d.%d)' % sys.version_info[:2]
    if not os.path.exists('/sys/class/net/tailscale0'):
        return 'the private network (Tailscale, its device tailscale0)'
    try:
        old = node_version(program('node')) < (22, 13)
    except (OSError, ValueError, subprocess.SubprocessError):
        old = True
    if old:
        return 'node 22.13 or later (the first on the PATH of fleetd)'
    try:
        ctypes.CDLL('libopus.so.0')
    except OSError:
        return 'the library libopus.so.0'
    return ''

class Page:
    """page.mjs, which runs the console's own voice page. Messages both ways: kind (1 letter), length (4 bytes), body."""
    def __init__(self, line):
        node, libc = program('node'), ctypes.CDLL(None)
        version = node_version(node)[0]
        # No files, programs, threads or addons, nothing of our environment, and what every object hangs on frozen. From 25 on the network needs a word too, which 22 does not know.
        rights = ['--permission', '--no-addons', '--frozen-intrinsics', '--disallow-code-generation-from-strings'] + ['--allow-net'] * (version >= 25)
        self.process = subprocess.Popen([node, *rights, os.path.join(HERE, 'page.mjs')], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                        env={}, preexec_fn=lambda: libc.prctl(1, signal.SIGKILL))        # it ends with us, however we end
        self.out, self.buf = bytearray(), b''
        for f in (self.process.stdin, self.process.stdout):
            os.set_blocking(f.fileno(), False)
        self.post(b'K', line)

    def post(self, kind, body=b''):
        self.out += kind + struct.pack('!I', len(body)) + body
        self.flush()
        if len(self.out) > WAITING:
            self.process.kill()

    def flush(self):
        try:
            del self.out[:os.write(self.process.stdin.fileno(), self.out)]
        except BlockingIOError:
            pass
        except OSError:
            self.out.clear()                  # it is gone; read() says so

    def read(self):
        """-> its messages; None: it is gone."""
        try:
            chunk = os.read(self.process.stdout.fileno(), 1 << 20)
        except BlockingIOError:
            return []
        if not chunk:
            return None
        self.buf, out = self.buf + chunk, []
        while len(self.buf) >= 5 and len(self.buf) >= 5 + (n := struct.unpack('!I', self.buf[1:5])[0]):
            out.append((self.buf[:1], self.buf[5:5 + n]))
            self.buf = self.buf[5 + n:]
        return out if len(self.buf) < 1 << 25 else None

class Call:
    def __init__(self, conn, line):
        told = json.loads(line)
        self.conn, self.me, self.most = conn, told['media_ip'], float(told.get('most_s') or 600)
        self.peer, self.at = conn.getpeername(), conn.getsockname()
        if told['peer'].rpartition(':')[0] != self.peer[0] or self.me != self.at[0] or self.me == '0.0.0.0' or not re.fullmatch(r'http://127\.0\.0\.1:\d{1,5}', told['base']):
            raise ValueError('not the connection or not the console it was told of')
        conn.setblocking(False)
        self.frames, self.out, self.timers, self.serial = Frames(), bytearray(), [], 0
        self.start = time.monotonic()
        self.tag, self.heads, self.cid, self.cseq, self.final, self.ours = '%08x' % random.getrandbits(32), None, '', 0, b'', 0
        self.ready = self.opened = self.over = self.line_gone = self.told = False
        self.answered, self.bye, self.until, self.media, self.codec, self.due = 0, None, 0, None, None, 0
        self.dead_s = DEAD_S
        self.page = Page(line)
        self.later(FIRST_S, lambda: self.answered or self.end('us, not answered in time' if self.cid else 'no call came'))
        # Both count from here and nothing takes them back: her last words, and the end.
        self.later(self.most, lambda: self.answered and not self.over and self.page.post(b'T'))
        self.later(self.most + 12, lambda: self.end('us, the longest time is over'))

    def later(self, delay, fn):
        self.serial += 1
        heapq.heappush(self.timers, (time.monotonic() + delay, self.serial, fn))

    def send(self, data=b''):
        if self.line_gone:
            return
        self.out += data
        try:
            del self.out[:self.conn.send(self.out)]
        except BlockingIOError:
            pass
        except OSError:
            self.line_gone = True
        if len(self.out) > WAITING:           # he asks and does not take the answers
            self.out.clear()
            self.line_gone = True

    def reply(self, heads, status, sdp='', extra=()):
        via = [v for n, v in heads if n == 'via']
        top, comma, rest = via[0].partition(',')
        via[0] = re.sub(r';\s*rport(?=;|$)', ';rport=%d' % self.peer[1], top) + ';received=' + self.peer[0] + comma + rest
        to = get(heads, 'to')
        out = ['SIP/2.0 ' + status, *('Via: ' + v for v in via), *('Record-Route: ' + v for n, v in heads if n == 'record-route'), 'From: ' + get(heads, 'from'),
               'To: ' + to + ('' if ';tag=' in to or status.startswith('100') else ';tag=' + self.tag), 'Call-ID: ' + get(heads, 'call-id'), 'CSeq: ' + get(heads, 'cseq'),
               'Contact: <sip:her@%s:%d;transport=tcp>' % self.at[:2], 'Allow: INVITE, ACK, BYE, CANCEL, OPTIONS, UPDATE', *extra]
        data = '\r\n'.join(out + (['Content-Type: application/sdp'] if sdp else []) + ['Content-Length: %d' % len(sdp), '', sdp]).encode()
        self.send(data)
        return data

    def ask(self, method):
        """A request of ours inside the call."""
        self.ours += 1
        target = re.search(r'<([^<>\s]+)>', get(self.heads, 'contact'))
        me = re.sub(r';\s*tag=.*', '', get(self.heads, 'to'))
        return '\r\n'.join(['%s %s SIP/2.0' % (method, target[1] if target else 'sip:%s:%d' % self.peer[:2]), 'Via: SIP/2.0/TCP %s:%d;branch=z9hG4bK%s%d;rport' % (*self.at[:2], self.tag, self.ours),
                            *('Route: ' + v for n, v in self.heads if n == 'record-route'), 'Max-Forwards: 70', 'From: %s;tag=%s' % (me, self.tag), 'To: ' + get(self.heads, 'from'),
                            'Call-ID: ' + self.cid, 'CSeq: %d %s' % (self.ours, method), 'Content-Length: 0', '', '']).encode()

    def message(self, start, heads, body):
        num, method = get(heads, 'cseq').split()
        if start[0] == 'SIP/2.0':             # an answer to one of our questions
            if method == 'BYE' and self.bye and start[1] >= '200':
                log('our hang-up is answered (%s) after %d ms' % (start[1], 1000 * (time.monotonic() - self.bye)))
                self.bye = None
            return
        method, num, mine = start[0], int(num), get(heads, 'call-id') == self.cid
        if method == 'ACK':
            if mine and num == self.cseq and not self.told:
                self.told = True
                self.later(SILENT_S, self.open)
        elif method == 'OPTIONS':
            self.reply(heads, '200 OK', extra=['Accept: application/sdp'])
        elif method == 'BYE' and mine:
            self.reply(heads, '200 OK')
            self.end('the caller', False)
        elif method == 'CANCEL' and mine:
            self.reply(heads, '200 OK')
            if not self.answered and not self.over:
                self.reply(self.heads, '487 Request Terminated')
                self.end('the caller, cancelled', False)
        elif method in ('INVITE', 'UPDATE'):
            self.invite(method, num, mine, heads, body)
        else:
            self.reply(heads, '481 Call Does Not Exist' if method in ('BYE', 'CANCEL') else '405 Method Not Allowed')
            if method == 'BYE' and not self.cid:   # he hung up the call before, whose connection was gone: no call comes on this one
                self.end('the caller, the call before this connection', False, 1)

    def invite(self, method, num, mine, heads, body):
        if self.over or self.cid and not mine:
            return self.reply(heads, '486 Busy Here')
        if mine and method == 'INVITE' and num == self.cseq:
            return self.send(self.final)      # the same request again
        new = offer(body) if body.strip() else None
        if not self.cid:
            if method == 'UPDATE' or ';tag=' in get(heads, 'to'):
                return self.reply(heads, '481 Call Does Not Exist')
            self.cid = get(heads, 'call-id')
        if body.strip() and not new or not body.strip() and not self.answered:
            self.reply(heads, '488 Not Acceptable Here')
            return self.answered or self.end('us, no usable codec, or media encryption is on', False)
        if mine and not self.answered:
            return self.reply(heads, '491 Request Pending')
        self.heads, self.codec = heads, new or self.codec
        if method == 'UPDATE':
            if new:
                self.media.take(new)
            return self.reply(heads, '200 OK', self.media.sdp() if new else '')
        self.cseq = num
        if mine:
            return self.answer()
        log('call begins; %s' % new['codec'])
        self.reply(heads, '100 Trying')
        self.final = self.reply(heads, '180 Ringing')
        if self.ready:
            self.answer()

    def answer(self):
        self.media = self.media or Media(self.me, self.peer[0])
        self.media.take(self.codec)
        self.final = self.reply(self.heads, '200 OK', self.media.sdp())
        if not self.answered:
            self.answered = self.due = time.monotonic()
            log('answered %d ms after the start' % (1000 * (self.answered - self.start)))
            self.later(32, lambda: self.told or self.line_gone or self.end('us, never confirmed'))
            self.awake()

    def awake(self):
        """A small question each 15 s: the way stays open through a box that forgets idle ways, and a dead one is noticed."""
        if not self.over:
            self.later(15, lambda: self.over or (self.send(self.ask('OPTIONS')), self.awake()))

    def open(self):
        """She begins to listen and to speak once his sound path stands."""
        if not self.opened and not self.over:
            self.opened = True
            self.page.post(b'O')

    def end(self, who, tell=True, within=6):
        if self.over:
            return
        self.over, now, m = True, time.monotonic(), self.media
        self.until = now + within
        if tell and self.cid:
            if self.answered:
                self.bye = now
                self.again(self.ask('BYE'), 1)
            else:
                self.reply(self.heads, '480 Temporarily Unavailable')
        self.page.post(b'H')
        log('ends, by %s; length %.1f s' % (who, now - self.answered if self.answered else 0) + ('; from him: gaps %d, lost %d, her own sound %d, of others %d; to him: %d packets, %d late' % (m.gaps, m.lost, m.own, m.strange, m.sent, m.late) if m else ''))
        if m:
            m.sock.close()

    def again(self, data, wait):
        if self.bye:
            self.send(data)
            self.later(wait, lambda: self.again(data, 2 * wait))

    def heard(self, kind, body):
        if kind == b'R':
            self.ready = True
            log('the page is ready %d ms after the start' % (1000 * (time.monotonic() - self.start)))
            if self.cid and not self.answered and not self.over:
                self.answer()
        elif kind == b'P' and self.media and not self.over:
            self.media.hers.extend(body[i:i + len(SILENCE)] for i in range(0, len(body), len(SILENCE)))
        elif kind == b'X' and self.media:
            self.media.hers.clear()
        elif kind == b'L':
            log('page: ' + body.decode())
        elif kind == b'E':
            self.end('us, the page ended its call')

    def tick(self):
        now, m = time.monotonic(), self.media
        while now >= self.due:
            m.late += now - self.due > 0.01
            self.due = self.due + 0.02 if now - self.due < 1 else now + 0.02
            m.play()
            if not self.opened:
                continue
            if m.hole:
                if word := m.told():
                    self.page.post(b'G', json.dumps(word).encode())
            elif not (0.3 < now - (m.arrived or now) < 8 and m.broke(m.arrived)):      # cut while speaking: the page waits, and sends no half of it
                self.page.post(b'P', m.mic())
        if m.first and not self.opened and now - m.first > 0.2:
            self.open()
        if now - max(self.answered, m.arrived or 0) > self.dead_s:
            self.end('us, no sound for %d s' % self.dead_s)

    def run(self):
        stop, wake = os.pipe()
        os.set_blocking(wake, False)
        signal.set_wakeup_fd(wake)
        signal.signal(signal.SIGTERM, lambda *_: None)
        gone = False
        while not (self.over and (time.monotonic() > self.until or gone and (self.line_gone or not self.bye and not self.out))):
            live = self.answered and not self.over
            due = [t[0] for t in self.timers[:1]] + [self.due] * bool(live) + [self.until] * self.over
            reads = [stop] + [self.conn] * (not self.line_gone) + [self.page.process.stdout] * (not gone) + ([self.media.sock] if live else [])
            page_in = self.page.process.stdin
            ready, free, _ = select.select(reads, [self.conn] * bool(self.out and not self.line_gone) + [page_in] * bool(self.page.out and not gone), [], max(0, min(due + [time.monotonic() + 1]) - time.monotonic()))
            if stop in ready:
                os.read(stop, 64)
                self.end('us, stopped')
                self.until = min(self.until, time.monotonic() + 1.5)
                continue                      # what select found may be closed now
            if live and self.media.sock in ready:
                self.media.read()
            if self.conn in ready:
                try:
                    chunk = self.conn.recv(65536)
                except BlockingIOError:
                    chunk = None
                except OSError:
                    chunk = b''
                if chunk == b'':
                    self.line_gone = True
                for m in self.frames.feed(chunk or b''):
                    self.message(*m)
            if self.page.process.stdout in ready:
                got = self.page.read()
                gone = got is None
                for m in got or ():
                    self.heard(*m)
            if self.out:
                self.send()
            if page_in in free:
                self.page.flush()
            # The sound is the call: once some of his has come, a closed connection alone ends nothing.
            if self.line_gone and self.dead_s == DEAD_S and self.media and self.media.first and not self.over:
                self.dead_s = LONE_S
                log('the connection closed; the call goes on by its sound')
            if gone or self.line_gone and self.dead_s == DEAD_S:
                self.end('the connection' if self.line_gone else 'us, the page is gone')
            while self.timers and self.timers[0][0] <= time.monotonic():
                heapq.heappop(self.timers)[2]()
            if self.answered and not self.over:
                self.tick()

def main():
    if sys.argv[1:] == ['--check']:
        need = lacks()
        return print('Calls need %s on this computer.' % need if need else '')
    conn = socket.socket(fileno=3)
    os.set_inheritable(3, False)
    line = b''
    while len(line) < 65536 and select.select([4], [], [], 5)[0] and (chunk := os.read(4, 65536)):
        line += chunk
    os.close(4)
    call = None
    try:
        call = Call(conn, line)
        call.run()
    except Exception as e:                    # its kind alone: the text of an error may quote the call
        at = e.__traceback__
        while at.tb_next:
            at = at.tb_next
        log('ends by a fault of kind %s at %s:%d' % (type(e).__name__, os.path.basename(at.tb_frame.f_code.co_filename), at.tb_lineno))
        if call:
            call.end('us, a wrong message' if isinstance(e, ValueError) else 'us, a fault', within=1)
    finally:
        if call:
            call.page.process.kill()
            call.page.process.wait()
        conn.close()

if __name__ == '__main__':
    main()
