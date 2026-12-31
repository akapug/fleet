package main

import (
	"bytes"
	"compress/zlib"
	"encoding/binary"
	"hash/crc32"
	"image/png"
	"io"
	"slices"
	"strings"
	"unicode/utf8"
)

const (
	maxPixelBytes  = 1 << 28 // Unpacked pixels of one PNG.
	maxPictureText = 1 << 22 // Unpacked text of one PNG.
)

// judgedBytes is a file before and after as the scans compare them. A picture that was none before, or did not read whole, adds
// all its words: the noise of the old bytes must not pay for a name in the new ones.
func judgedBytes(old, now []byte) (was, words []byte, picture bool) {
	if words, picture = pictureWords(now); !picture {
		return old, now, false
	}
	was, _ = pictureWords(old)
	return was, words, true
}

// readPictures puts a picture's words in the place of what git log printed of it. The log shows changed lines alone, which do not
// say where a chunk begins, so the whole files are read, all in one git process. Where that fails, the log's bytes are judged.
func readPictures(root string, files []addedFile) {
	var at []int
	var specs []string
	for i, f := range files {
		if !strings.ContainsAny(f.path, "\r\n") && slices.ContainsFunc(f.added, func(line string) bool { return !utf8.ValidString(line) }) {
			at = append(at, i)
			specs = append(specs, f.commit+"^:"+f.path, f.commit+":"+f.path)
		}
	}
	blobs, _, err := readGitBatchObjects(root, specs, true)
	if err != nil {
		return
	}
	for k, i := range at {
		if was, words, picture := judgedBytes(blobs[2*k], blobs[2*k+1]); picture {
			files[i].added = strings.Split(string(newLines(was, words)), "\n")
			files[i].removed = strings.Split(string(newLines(words, was)), "\n")
		}
	}
}

// pictureWords is what a scan reads of b, if b is a PNG that reads whole.
func pictureWords(b []byte) (words []byte, whole bool) {
	if _, err := png.DecodeConfig(bytes.NewReader(b)); err != nil { // The signature, and values of IHDR that go together.
		return nil, false
	}
	words, rest, kind := slices.Clone(b[:8]), b[8:], ""
	var head, pixels []byte
	textLeft := int64(maxPictureText)
	for kind != "IEND" {
		if len(rest) < 12 {
			return nil, false
		}
		n := uint64(binary.BigEndian.Uint32(rest))
		if n > uint64(len(rest)-12) || crc32.ChecksumIEEE(rest[4:8+n]) != binary.BigEndian.Uint32(rest[8+n:]) {
			return nil, false
		}
		kind = string(rest[4:8])
		data := rest[8 : 8+n]
		read := data
		switch {
		case (head == nil) != (kind == "IHDR"), kind == "acTL": // Go's reader passes over an unknown chunk before the first.
			return nil, false
		case kind == "IHDR":
			head = data
		case kind == "IDAT":
			pixels = append(pixels, data...)
			read = nil
		case kind == "zTXt", kind == "iTXt":
			packed, ok := packedText(kind, data)
			if !ok {
				return nil, false
			}
			if packed != nil {
				text := bytes.NewBuffer(append(slices.Clone(data[:len(data)-len(packed)]), '\n'))
				n, ok := inflate(packed, text, textLeft)
				if !ok {
					return nil, false
				}
				textLeft -= n
				read = text.Bytes()
			}
		}
		// Its length and checksum are proven above: reckoned from the data, nobody's word, and letters by chance too.
		words = append(append(append(words, kind...), read...), '\n')
		rest = rest[12+n:]
	}
	// Each row unpacks to one byte for the filter, and the row's bits.
	w, h := int64(binary.BigEndian.Uint32(head)), int64(binary.BigEndian.Uint32(head[4:]))
	bits := int64(head[8]) * map[byte]int64{0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[head[9]]
	if head[12] != 0 || w > maxPixelBytes || h > maxPixelBytes/(1+(w*bits+7)/8) {
		return nil, false
	}
	size := h * (1 + (w*bits+7)/8)
	if n, ok := inflate(pixels, io.Discard, size); !ok || n != size {
		return nil, false
	}
	return append(words, rest...), true
}

// packedText is the compressed end of a zTXt or iTXt chunk, nil for an iTXt that stands open, false for a malformed chunk.
func packedText(kind string, data []byte) (packed []byte, ok bool) {
	_, rest, ok := bytes.Cut(data, []byte{0})
	if kind == "zTXt" {
		if !ok || len(rest) < 1 || rest[0] != 0 {
			return nil, false
		}
		return rest[1:], true
	}
	if !ok || len(rest) < 2 || rest[0] > 1 || rest[1] != 0 {
		return nil, false
	}
	open := rest[0] == 0
	_, rest, ok = bytes.Cut(rest[2:], []byte{0}) // The language, then the keyword in it.
	_, rest, more := bytes.Cut(rest, []byte{0})
	if !ok || !more {
		return nil, false
	}
	if open {
		return nil, true
	}
	return rest, true
}

// inflate unpacks one zlib stream into w: false when it is broken, unpacks to more than most, or has bytes after its end.
func inflate(packed []byte, w io.Writer, most int64) (int64, bool) {
	in := bytes.NewReader(packed)
	z, err := zlib.NewReader(in)
	if err != nil {
		return 0, false
	}
	n, err := io.Copy(w, io.LimitReader(z, most+1))
	return n, err == nil && n <= most && in.Len() == 0
}
