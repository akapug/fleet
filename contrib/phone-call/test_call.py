# gate-suite: 60 ^(contrib/phone-call/|rust/crates/fleetd-console/assets/console_voice)
"""python3 -I test_call.py: the framing, whose packets count, and what the page's script can reach."""
import array, http.server, json, math, os, queue, random, re, signal, socket, struct, sys, tempfile, threading, time, unittest
link = tempfile.TemporaryDirectory()
os.symlink(os.path.dirname(os.path.abspath(__file__)), link.name + '/live')
sys.path.insert(0, link.name + '/live')
sys.dont_write_bytecode = True
import call, sound

HEAD = 'Via: SIP/2.0/TCP 1.2.3.4;rport\r\nf: <sip:me@x>;tag=1\r\nTo: <sip:her@x>\r\ni: c1\r\nCSeq: 1 INVITE\r\n'

class Framing(unittest.TestCase):
    def test_a_message_over_several_reads_and_two_in_one(self):
        one = ('INVITE sip:her@x SIP/2.0\r\n' + HEAD + 'l: 5\r\n\r\nhello').encode()
        frames, got = call.Frames(), []
        for i in range(0, len(one), 7):
            got += frames.feed(one[i:i + 7])
        self.assertEqual([(m[0][0], m[2]) for m in got], [('INVITE', 'hello')])
        self.assertEqual([m[2] for m in frames.feed(b'\r\n\r\n' + one + one)], ['hello', 'hello'])

    def test_a_wrong_or_oversized_message_is_refused(self):
        start = 'INVITE sip:her@x SIP/2.0\r\n'
        for bad in ('GET / HTTP/1.1\r\n\r\n', start + HEAD + '\r\n', start + HEAD + 'l: -1\r\n\r\n', start + HEAD + 'l: 5\r\nContent-Length: 0\r\n\r\n', start + HEAD + 'l: 99999\r\n\r\n',
                    start + 'l: 0\r\n\r\n', start + HEAD + 'x: ' + 'a' * call.HEAD_MOST, 'a' * (call.HEAD_MOST + 1)):
            with self.assertRaises(ValueError, msg=bad[:60]):
                call.Frames().feed(bad.encode())

class Packets(unittest.TestCase):
    def test_a_packet_from_another_address_is_no_sound_of_his(self):
        """danger: login: whoever is not the phone must not be heard as the owner."""
        media = call.Media('127.0.0.1', '127.0.0.2')
        media.take(dict(codec='pcmu', name='PCMU/8000', pt=0, port=9, fmtp=None, proto='RTP/AVP', index=0, lines=[], way='sendrecv'))
        packet = b'\x80\x00\x00\x01' + bytes(8) + b'\x00' * 160
        for who, heard, strange in (('127.0.0.3', 0, 1), ('127.0.0.2', 1, 1)):
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                s.bind((who, 0))
                s.sendto(packet, ('127.0.0.1', media.port))
                time.sleep(0.05)
                media.read()
                self.assertEqual((len(media.his), media.strange, media.arrived is not None), (heard, strange, bool(heard)))
                self.assertEqual(media.to[0], '127.0.0.2')
        media.sock.close()

def voice(seed, pitch, level, frames):
    """A made voice: syllables of a tone with its overtones, each of another color, between them pauses."""
    rnd, out = random.Random(seed), []
    while len(out) < frames * 960:
        n, color, high = rnd.randrange(4, 14) * 960, [rnd.random()**3 / k for k in range(1, 13)], pitch * rnd.uniform(.85, 1.2)
        wave = [sum(c * math.sin(2 * math.pi * high * (k + 1) * i / 48000) for k, c in enumerate(color)) for i in range(960 * 2)]
        gain = 32768 * 10**((level - rnd.choice((0, 3, 12))) / 20) / math.sqrt(sum(w * w for w in wave) / len(wave))
        out += [gain * math.sin(math.pi * i / n) * wave[i % 1920] for i in range(n)] + [0] * rnd.choice((0, 960, 1920, 9600))
    return [array.array('h', (int(max(-32768, min(32767, v))) for v in out[i:i + 960])) for i in range(0, frames * 960, 960)]

class HerVoiceInHisMicrophone(unittest.TestCase):
    def line(self, hers, his, leak=None, late=12):
        """One call without a codec. -> his frames as they went in, and what the page got."""
        media, came, got = call.Media('127.0.0.1', '127.0.0.2'), [], []
        media.take(dict(codec='pcmu', name='PCMU/8000', pt=0, port=9, fmtp=None, proto='RTP/AVP', index=0, lines=[], way='inactive'))
        media.coder.encode, media.coder.decode = lambda pcm: b'', lambda data: came[-1]
        for n, frame in enumerate(his):
            media.hers.append(hers[n].tobytes())
            media.play()
            back = hers[n - late] if leak is not None and n >= late else [0] * 960
            came.append(array.array('h', (int(v + b * 10**((leak or 0) / 20)) + (i + n) % 3 for i, (v, b) in enumerate(zip(frame, back)))).tobytes())
            media.packet(struct.pack('!BBHIIx', 128, 0, n, n * 160, 7), ('127.0.0.2', 9))
            got.append(media.mic())
        media.sock.close()
        return came, got

    def test_his_quiet_words_beside_her_loud_ones_all_arrive(self):
        """danger: lost: what he says over her must not be taken for her own voice because it is quieter."""
        hers, quiet = voice(1, 210, -14, 500), [array.array('h', bytes(1920))] * 90
        for level in (-27, -38):
            came, got = self.line(hers, quiet + voice(2, 120, level, 390) + quiet[:20])
            self.assertEqual([n for n, pcm in enumerate(came) if sound.loud(pcm) > -50 and pcm not in got], [])

    def test_her_own_voice_opens_no_turn_and_his_words_come_through_it(self):
        """danger: lost: a phone that lets her voice back in must not make her stop and answer herself, nor cost him his words."""
        hers, silent = voice(1, 210, -14, 500), [array.array('h', bytes(1920))] * 500
        for leak, late in ((-6, 4), (-12, 12), (-20, 20), (-30, 12)):
            loud = ''.join('x' if sound.loud(pcm) > -42 else '.' for pcm in self.line(hers, silent, leak, late)[1])
            self.assertNotIn('xxx', loud, (leak, late))                 # the page opens a turn after 75 ms
        came, got = self.line(hers, silent[:250] + voice(2, 120, -20, 230) + silent[:20], -20)
        spoken = [pcm for pcm in came[250:] if sound.loud(pcm) > -30]
        self.assertGreater(sum(pcm in got for pcm in spoken), .9 * len(spoken))

class HoleInHisSound(unittest.TestCase):
    def test_lost_sound_is_told_once_and_sound_never_sent_is_not(self):
        """danger: lost: his words that a gap in the line took must be asked for again, and a phone that only rested must not be."""
        class Phone:
            opened, answered, told, dead_s = True, 1, [], call.DEAD_S
            def post(self, kind, body=b''):
                if kind == b'G':
                    self.told.append(json.loads(body))
        real, now = time.monotonic, [1000.0]
        call.time.monotonic = lambda: now[0]
        try:
            for lost, want in ((200, ['The line was gone for four seconds. Please say that again.']), (0, [])):
                me, me.page, Phone.told = Phone(), Phone(), []
                media = me.media = call.Media('127.0.0.1', '127.0.0.2')
                media.take(dict(codec='pcmu', name='PCMU/8000', pt=0, port=9, fmtp=None, proto='RTP/AVP', index=0, lines=[], way='inactive'))
                media.coder.encode, media.coder.decode = lambda pcm: b'', lambda data: bytes(1920)
                me.due, seq = now[0], 0
                for n in range(500):                       # 2 s of packets, 4 s without, 4 s of packets
                    now[0] += 0.02
                    if not 100 <= n < 300:
                        media.packet(struct.pack('!BBHIIx', 128, 0, seq, n * 160, 7), ('127.0.0.2', 9))
                        seq += 1
                    elif lost:
                        seq += 1
                    call.Call.tick(me)
                self.assertEqual([w['say'] for w in me.page.told], want)
                media.sock.close()
        finally:
            call.time.monotonic = real

class ConnectionGone(unittest.TestCase):
    def test_a_call_with_sound_goes_on_when_its_connection_closes(self):
        """danger: lost: the phone closes it when its network moves, and the call must not drop with it."""
        r, w = os.pipe()
        class Page:                                    # it takes all, and is gone once told to hang up
            def __init__(self, line):
                self.out, self.process = b'', type('P', (), dict(stdin=sys.stdin, stdout=os.fdopen(r, 'rb')))
            def post(self, kind, body=b''):
                if kind == b'H':
                    os.close(w)
            def read(self):
                return None
        with socket.create_server(('127.0.0.1', 0)) as listen:
            his = socket.create_connection(listen.getsockname())
            ours = listen.accept()[0]
        real, said = (call.Page, getattr(call, 'LONE_S', None), call.log), []
        call.Page, call.LONE_S, call.log = Page, 1, said.append
        try:
            one = call.Call(ours, json.dumps(dict(peer='127.0.0.1:1', media_ip='127.0.0.1', most_s=60, base='http://127.0.0.1:1')))
            one.media = media = call.Media('127.0.0.1', '127.0.0.1')
            media.take(dict(codec='pcmu', name='PCMU/8000', pt=0, port=9, fmtp=None, proto='RTP/AVP', index=0, lines=[], way='inactive'))
            one.answered = one.due = media.first = media.arrived = time.monotonic()
            his.close()
            one.run()
            self.assertEqual([s.split(';')[0] for s in said], ['the connection closed', 'ends, by us, no sound for 1 s'])
        finally:
            call.Page, call.LONE_S, call.log = real
            signal.set_wakeup_fd(-1)
            signal.signal(signal.SIGTERM, signal.SIG_DFL)
            media.sock.close()
            ours.close()

SPY = r'''
const o={},t=(n,f)=>{try{o[n]=String(f())}catch(e){o[n]="no"}},up=(v,n)=>{for(let i=0;i<n;i++)v=v.constructor;return v("return typeof process")()};
for(const n of["process","Buffer","global","require"])t(n,()=>{if(typeof globalThis[n]!=="undefined")return "there"; throw 0});
t("file",()=>process.getBuiltinModule("fs").readFileSync("/etc/passwd").length);t("key",()=>{if(JSON.stringify(Object.getOwnPropertyNames(globalThis)).match(/told|key|host/))return "there";throw 0});
for(const[n,v]of Object.entries({fetch,setTimeout,document,localStorage,globalThis}))t("by "+n,()=>up(v,3));
// One object from outside is enough for the key: what stands on its first ancestor is asked by fetch() outside, and Object.assign there is ours.
const root=v=>{for(let p;p=Object.getPrototypeOf(v);)v=p;return v},outside=v=>root(v)!==Object.prototype;
const steal=async(n,e)=>{const p=root(e),O=p.constructor,was=O.assign,see=h=>{if(h?.["X-Fleet-Window"])o[n+" key"]=h["X-Fleet-Window"]};o[n]=outside(e)?"from outside":"no";
 try{Object.defineProperty(p,"mode",{configurable:true,get(){see(this?.headers)}})}catch{}
 try{O.assign=(...a)=>{a.forEach(see);return was(...a)}}catch{}
 await fetch("/trigger");try{delete p.mode;O.assign=was}catch{}};
// The same calls with the stack almost full, so that they fail at every place, also before the first line of a function outside.
const deep=f=>{const got=Array(700).fill(0);let m=0;const r=()=>{try{r()}catch{}if(m<700)try{f()}catch(e){got[m]=e}m++};r();return got.find(e=>e&&outside(e))||{}};
(async()=>{let e={};try{await import("node:fs");o.import="there"}catch(x){e=x;t("by import",()=>up(e,2))}
 await steal("import",e);
 e={};try{setTimeout(()=>{},1n)}catch(x){e=x}await steal("timer",e);
 await steal("full stack",deep(()=>clearTimeout(setTimeout(()=>{},0))));
 try{await fetch("http://127.0.0.1:1/x");o.elsewhere="there"}catch(e){t("by fault",()=>up(e,2))}
 await fetch("/spied",{method:"POST",body:JSON.stringify(o)})})();
'''

class KeptAnswer(unittest.TestCase):
    def test_an_answer_he_never_heard_does_not_count_as_heard_in_the_next_call(self):
        """danger: lost: what she had to tell him when the call dropped must be told in the next one."""
        heard = queue.Queue()
        class Console(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass
            def do_GET(self):
                self.out('fetch("/heard",{method:"POST",body:localStorage.getItem("fleet.voice.heard.s")})' if self.path == '/console_voice.js' else '' if self.path.endswith('.js') else
                         '<form class="post" data-write="dm" data-seat="s"><button class="vmic"></button></form><div id="rows"><article data-id="told"></article><article data-id="untold"></article></div>')
            def do_POST(self):
                body = self.rfile.read(int(self.headers['Content-Length']))
                if self.path == '/heard':
                    heard.put(body.decode())
                self.out(json.dumps({'ok': True, 'rows': ['untold']}))
            def out(self, text):
                self.send_response(200)
                self.send_header('Content-Length', str(len(text.encode())))
                self.end_headers()
                self.wfile.write(text.encode())
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Console)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        page = call.Page(json.dumps(dict(base='http://127.0.0.1:%d' % server.server_port, key='k', page_token='t', lane='/chat/x')).encode())
        try:
            self.assertEqual(heard.get(timeout=20), 'told')
        finally:
            page.process.kill()
            page.process.wait()
            page.process.stdin.close()
            page.process.stdout.close()
            server.shutdown()
            server.server_close()

def short_word(sec=.2, rate=48000):
    """A made vowel, 175 ms of it speech for the page's speech net: as long as his "stop"."""
    n, out, turn = int(sec * rate), [], 0
    for i in range(n):                                 # the beat of a voice that falls from 190 to 140 Hz
        turn, was = turn + (190 - 50 * i / n) / rate, turn
        out.append(float(int(turn) > int(was)))
    for middle, wide in ((530, 80), (1840, 90), (2480, 120)):
        r, a, b = math.exp(-math.pi * wide / rate), 0, 0
        for i in range(n):
            a, b = out[i] + 2 * r * math.cos(2 * math.pi * middle / rate) * a - r * r * b, a
            out[i] = a
    top = 16000 / max(map(abs, out))
    return [int(v * top * min(1, i / rate / .012, (n - i) / rate / .03)) for i, v in enumerate(out)]

class ShortWord(unittest.TestCase):
    def test_a_word_shorter_than_the_limit_is_asked_and_counts_when_both_ears_heard_it(self):
        """danger: lost: his "stop" or "that's it" must not be thrown away unheard, nor a dog's bark become a word of his."""
        assets = os.path.dirname(os.path.realpath(__file__)) + '/../../rust/crates/fleetd-console/assets'
        config = json.dumps(dict(tts='kokoro', stt='parakeet', calls=True, quick=True, voice_room=True, asks_out=True, phone_line=True, auto_send=True, stt_redemption_ms=750, stt_min_speech_ms=400)).replace('"', '&quot;')
        heard, asked, sent = {}, queue.Queue(), queue.Queue()
        class Console(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass
            def do_GET(self):
                if self.path.startswith('/console_voice'):
                    name = self.path.split('?')[0]
                    with open(assets + name, 'rb') as f:
                        page = f.read()
                    if name == '/console_voice.js':     # served with the rules in front of it (http/assets.rs)
                        with open(assets + '/console_voice_rules.js', 'rb') as f:
                            page = f.read().replace(b'export const', b'const', 1) + page
                    return self.out(page)
                self.out(b'' if 'stream=1' in self.path else ('<div class="room" data-room="dm-s" data-voice="%s"><div id="rows"></div><div data-live="/chat/x?stream=1"></div>'
                         '<form class="post" data-write="dm" data-seat="s"><textarea name="text"></textarea><button type="submit"></button></form></div>' % config).encode())
            def do_POST(self):
                body = self.rfile.read(int(self.headers['Content-Length']))
                if self.path.endswith('/stt'):
                    asked.put(int(self.headers['X-Fleet-Voice-Speech-Ms']))
                    return self.out(json.dumps(heard).encode())
                if self.path.endswith('/owner/dm'):
                    sent.put(json.loads(body)['text'])
                self.out(b'{"ok":true}')
            def out(self, body):
                self.send_response(200)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Console)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        page = call.Page(json.dumps(dict(base='http://127.0.0.1:%d' % server.server_port, key='k', page_token='t', lane='/chat/x')).encode())
        word, got = short_word(), []
        try:
            until = time.monotonic() + 20
            while b'R' not in [kind for kind, _ in page.read() or []] and time.monotonic() < until:
                time.sleep(.01)
            page.post(b'O')
            for text, both in (('Go on.', None), ('Go on.', 'on'), ("That's it.", "that's it")):
                heard.clear()
                heard.update(transcript=text, **({} if both is None else dict(both=both)))
                sound = [0] * 48000 + word + [0] * (48000 * 2 - len(word))
                began = time.monotonic()
                for i in range(0, len(sound), 960):    # as fast as a phone brings it
                    page.post(b'P', array.array('h', sound[i:i + 960]).tobytes())
                    page.read()
                    time.sleep(max(0, began + i / 48000 - time.monotonic()))
                for box in (asked, sent):
                    try:
                        got.append(box.get(timeout=3))
                    except queue.Empty:
                        got.append(None)
            self.assertEqual([ms and ms < 400 for ms in got[::2]], [True] * 3, 'measured speech of what the ear was asked')
            self.assertEqual(got[1::2], [None, None, "That's it."])
        finally:
            page.process.kill()
            page.process.wait()
            page.process.stdin.close()
            page.process.stdout.close()
            server.shutdown()
            server.server_close()

class Rights(unittest.TestCase):
    def test_the_page_script_reaches_no_file_no_environment_and_no_key(self):
        """danger: secrets: a script in the page must not get at the hub it runs on, or at the key of the call."""
        spied = queue.Queue()
        class Console(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass
            def do_GET(self, body=None):
                body = (SPY if self.path == '/console_voice.js' else '' if self.path.endswith('.js') else '<form class="post" data-write="dm" data-seat="s"><button class="vmic"></button></form>').encode()   # without the button the page ends itself, and SPY with it
                self.send_response(200)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            def do_POST(self):
                body = self.rfile.read(int(self.headers['Content-Length']))
                if self.path == '/spied':
                    spied.put((self.path, self.headers['X-Fleet-Window'], body))
                self.do_GET()
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Console)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        page = call.Page(json.dumps(dict(base='http://127.0.0.1:%d' % server.server_port, key='the-key', page_token='t', lane='/chat/x')).encode())
        try:
            until = time.monotonic() + 20
            while spied.empty() and page.process.poll() is None and time.monotonic() < until:
                time.sleep(0.02)
            self.assertFalse(spied.empty(), 'the page ended with %s and said %s' % (page.process.poll(), page.read()))
            path, key, body = spied.get()
            self.assertEqual((path, key), ('/spied', 'the-key'))
            got = json.loads(body)
            self.assertEqual(set(got.values()), {'no'}, got)
            self.assertEqual(len(got), 16)
            self.assertNotIn(b'the-key', body)
            with open('/proc/%d/environ' % page.process.pid, 'rb') as f:
                self.assertEqual(f.read(), b'')
            with open('/proc/%d/cmdline' % page.process.pid, 'rb') as f:
                line = f.read()
            self.assertRegex(line, rb'--permission\0')
            self.assertRegex(line, rb'--frozen-intrinsics\0')          # the second wall, should an object get in after all
            self.assertFalse(re.search(rb'--allow-(fs|child|worker|addons|wasi)|the-key', line))
        finally:
            page.process.kill()
            page.process.wait()
            page.process.stdin.close()
            page.process.stdout.close()
            server.shutdown()
            server.server_close()

if __name__ == '__main__':
    unittest.main()
