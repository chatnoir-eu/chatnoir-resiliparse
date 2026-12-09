// Copyright 2026 Kristian Rickert
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package main

// End-to-end tests against a running fastwarc-grpc server:
//
//	FASTWARC_SERVER=localhost:50061 go test ./...
//
// The interesting ones take the offsets and lengths the index claims and
// check them against the actual bytes of the file.

import (
	"bytes"
	"compress/gzip"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"testing"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/status"

	pb "example.com/warc-cdxj/internal/fastwarcpb"
)

const testData = "../../../test-data/"

func client(t *testing.T, addr string) pb.WarcServiceClient {
	t.Helper()
	conn, err := grpc.NewClient(addr,
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		grpc.WithDefaultCallOptions(grpc.MaxCallRecvMsgSize(16<<20)))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	return pb.NewWarcServiceClient(conn)
}

func index(t *testing.T, file string) ([]Entry, []byte) {
	t.Helper()
	data, err := os.ReadFile(testData + file)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	entries, err := Index(ctx, client(t, envOr("FASTWARC_SERVER", "localhost:50061")), bytes.NewReader(data))
	if err != nil {
		t.Fatal(err)
	}
	return entries, data
}

func TestGzipOffsetsPointAtExactlyOneMember(t *testing.T) {
	entries, data := index(t, "warcfile.warc.gz")
	if len(entries) != 16 {
		t.Fatalf("got %d entries, want 16", len(entries))
	}
	for _, e := range entries {
		slice := data[e.Offset : e.Offset+e.Length]

		// The slice must be one complete gzip member...
		zr, err := gzip.NewReader(bytes.NewReader(slice))
		if err != nil {
			t.Fatalf("%s: offset %d is not the start of a gzip member: %v", e.URL, e.Offset, err)
		}
		zr.Multistream(false)
		record, err := io.ReadAll(zr)
		if err != nil {
			t.Fatalf("%s: slice is not a complete gzip member: %v", e.URL, err)
		}
		// ...holding the record we indexed...
		if !bytes.HasPrefix(record, []byte("WARC/1.")) ||
			!bytes.Contains(record, []byte("WARC-Type: response")) ||
			!bytes.Contains(record, []byte("WARC-Target-URI: "+e.URL)) {
			t.Errorf("%s: member at %d holds a different record", e.URL, e.Offset)
		}
		// ...and the next member (or the end of the file) starts right after it.
		if rest := data[e.Offset+e.Length:]; len(rest) > 0 && !bytes.HasPrefix(rest, []byte{0x1f, 0x8b}) {
			t.Errorf("%s: length %d does not end at a member boundary", e.URL, e.Length)
		}
		if e.Status != 200 || e.Mime != "text/html" || e.Digest == "" {
			t.Errorf("%s: incomplete entry %+v", e.URL, e)
		}
	}
}

func TestPlainOffsetsPointAtRecordHeaders(t *testing.T) {
	entries, data := index(t, "warcfile.warc")
	if len(entries) != 16 {
		t.Fatalf("got %d entries, want 16", len(entries))
	}
	for _, e := range entries {
		record := data[e.Offset : e.Offset+e.Length]
		if !bytes.HasPrefix(record, []byte("WARC/1.")) || !bytes.Contains(record, []byte("WARC-Target-URI: "+e.URL)) {
			t.Errorf("%s: offset %d does not start this record", e.URL, e.Offset)
		}
		if rest := data[e.Offset+e.Length:]; len(rest) > 0 && !bytes.HasPrefix(rest, []byte("WARC/1.")) {
			t.Errorf("%s: length %d does not end where the next record starts", e.URL, e.Length)
		}
	}
}

func TestGzipWithoutRecordBoundariesIsRejected(t *testing.T) {
	data, err := os.ReadFile(testData + "warcfile.warc")
	if err != nil {
		t.Fatal(err)
	}
	var compressed bytes.Buffer
	writer := gzip.NewWriter(&compressed)
	if _, err := writer.Write(data); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	entries, err := Index(ctx, client(t, envOr("FASTWARC_SERVER", "localhost:50061")), &compressed)
	if err == nil || !strings.Contains(err.Error(), "compressed archives need one member or frame per record") {
		t.Fatalf("got %v and %d entries, want a record boundary error", err, len(entries))
	}
	if len(entries) != 0 {
		t.Fatalf("got %d entries, want no partial index", len(entries))
	}
}

func TestRecordWithoutDateIsLeftOut(t *testing.T) {
	record := func(uri, date string) string {
		http := "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\n\r\nhello"
		head := "WARC/1.0\r\nWARC-Type: response\r\n"
		if date != "" {
			head += "WARC-Date: " + date + "\r\n"
		}
		head += "WARC-Record-ID: <urn:uuid:2be52b4e-8dbf-4d7e-8050-990fcfdeab0c>\r\n" +
			"WARC-Target-URI: " + uri + "\r\n" +
			"Content-Type: application/http; msgtype=response\r\n" +
			fmt.Sprintf("Content-Length: %d\r\n\r\n", len(http))
		return head + http + "\r\n\r\n"
	}
	archive := record("http://example.com/dated", "2020-08-08T18:02:09Z") +
		record("http://example.com/undated", "") +
		record("http://example.com/misdated", "not-a-date") +
		record("http://example.com/last", "2020-08-08T18:02:10Z")

	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	entries, err := Index(ctx, client(t, envOr("FASTWARC_SERVER", "localhost:50061")), strings.NewReader(archive))
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 || entries[0].URL != "http://example.com/dated" || entries[1].URL != "http://example.com/last" {
		t.Fatalf("got %+v, want only the two dated captures", entries)
	}
	// The skipped records still mark where their neighbours end.
	if want := uint64(len(record("http://example.com/dated", "2020-08-08T18:02:09Z"))); entries[0].Length != want {
		t.Errorf("first entry is %d bytes long, want %d", entries[0].Length, want)
	}
	if entries[1].Offset+entries[1].Length != uint64(len(archive)) {
		t.Errorf("last entry ends at byte %d, want %d", entries[1].Offset+entries[1].Length, len(archive))
	}
}

func TestEveryCompressionIndexesTheSameCaptures(t *testing.T) {
	key := func(entries []Entry) string {
		var b strings.Builder
		for _, e := range entries {
			b.WriteString(e.URL + " " + e.Timestamp.String() + " " + e.Digest + "\n")
		}
		return b.String()
	}
	want, _ := index(t, "warcfile.warc")
	for _, file := range []string{"warcfile.warc.gz", "warcfile.warc.zst", "warcfile.warc.lz4"} {
		got, _ := index(t, file)
		if key(got) != key(want) {
			t.Errorf("%s indexes different captures than the uncompressed file", file)
		}
	}
}

func TestBrokenArchiveIsAnError(t *testing.T) {
	_, err := Index(context.Background(), client(t, envOr("FASTWARC_SERVER", "localhost:50061")),
		strings.NewReader("this is not a WARC file\n"))
	if err == nil || !strings.Contains(err.Error(), "broken at its start: Invalid WARC header") {
		t.Fatalf("got %v, want an invalid header error", err)
	}
}

func TestBrokenArchiveNamesTheLastGoodRecord(t *testing.T) {
	data, err := os.ReadFile(testData + "warcfile.warc")
	if err != nil {
		t.Fatal(err)
	}
	// Damage the start of the fourth record. The server reports a framing
	// error without a position, so the error must name the third record.
	starts := 0
	for i := 0; i < len(data); i++ {
		if bytes.HasPrefix(data[i:], []byte("WARC/1.0\r\nWARC-Type")) {
			if starts++; starts == 4 {
				data[i] = 'X'
				break
			}
		}
	}
	_, err = Index(context.Background(), client(t, envOr("FASTWARC_SERVER", "localhost:50061")), bytes.NewReader(data))
	if err == nil || !strings.Contains(err.Error(), "after the record at byte 1428: Invalid WARC header") {
		t.Fatalf("got %v, want an error naming the record at byte 1428", err)
	}
}

func TestMissingServerIsUnavailable(t *testing.T) {
	f, _ := os.Open(testData + "warcfile.warc.gz")
	defer f.Close()
	_, err := Index(context.Background(), client(t, "localhost:1"), f)
	if status.Code(err) != codes.Unavailable {
		t.Fatalf("got %v, want UNAVAILABLE", err)
	}
}

// failingReader returns some bytes, then an error, like a network download
// that breaks off.
type failingReader struct{ r io.Reader }

var errDownload = errors.New("connection reset by peer")

func (f *failingReader) Read(p []byte) (int, error) {
	n, err := f.r.Read(p)
	if err == io.EOF {
		return n, errDownload
	}
	return n, err
}

func TestInputErrorCancelsTheCall(t *testing.T) {
	data, _ := os.ReadFile(testData + "warcfile.warc.gz")
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	_, err := Index(ctx, client(t, envOr("FASTWARC_SERVER", "localhost:50061")),
		&failingReader{bytes.NewReader(data[:50_000])})

	// We want our own error back, and quickly. Without the cancel in Index
	// the server would wait for more input until the 10 s deadline.
	if !errors.Is(err, errDownload) {
		t.Fatalf("got %v, want the download error", err)
	}
	if ctx.Err() != nil {
		t.Fatal("Index only returned when the deadline ran out")
	}
}

func TestSURT(t *testing.T) {
	for in, want := range map[string]string{
		"http://www.Example.com/":                "com,example)/",
		"http://example.com":                     "com,example)/",
		"https://blog.example.co.uk/Path/x.html": "uk,co,example,blog)/path/x.html",
		"http://example.com:8080/a?b=2&a=1":      "com,example:8080)/a?a=1&b=2",
		"http://example.com:80/":                 "com,example)/",
		"http://06.live-radsport.ch/tippspiel/":  "ch,live-radsport,06)/tippspiel",
		"http://example.com/Index?B=2&a=1":       "com,example)/index?a=1&b=2",
	} {
		if got := SURT(in); got != want {
			t.Errorf("SURT(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestCDXJOutputIsSorted(t *testing.T) {
	entries, _ := index(t, "warcfile.warc.gz")
	var out bytes.Buffer
	if err := WriteCDXJ(&out, "warcfile.warc.gz", entries); err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 16 {
		t.Fatalf("got %d lines", len(lines))
	}
	for i := 1; i < len(lines); i++ {
		if lines[i-1] > lines[i] {
			t.Fatalf("line %d is out of order", i)
		}
	}
	if !strings.HasPrefix(lines[0], "ch,live-radsport,06)/fahrerstatistik_801/anthony_ravard.html 20200808171145 {") {
		t.Errorf("unexpected first line: %s", lines[0])
	}
}
