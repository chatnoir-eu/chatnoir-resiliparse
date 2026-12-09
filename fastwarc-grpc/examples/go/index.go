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

import (
	"context"
	"fmt"
	"io"
	"log"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	pb "example.com/warc-cdxj/internal/fastwarcpb"
)

// Entry is one line of a CDXJ index: where a capture of a URL lives in the
// WARC file.
type Entry struct {
	URL       string
	Timestamp time.Time
	Mime      string
	Status    int
	Digest    string
	Offset    uint64 // byte offset of the record in the file
	Length    uint64 // byte length of the record in the file
}

// indexedTypes are the record types a replay tool looks up by URL.
var indexedTypes = map[pb.WarcRecordType]bool{
	pb.WarcRecordType_WARC_RECORD_TYPE_RESPONSE: true,
	pb.WarcRecordType_WARC_RECORD_TYPE_REVISIT:  true,
	pb.WarcRecordType_WARC_RECORD_TYPE_RESOURCE: true,
}

// [start-config]
// indexConfig asks for metadata only. We need every record, including the
// ones we don't index, because the next record's position is how we learn
// where the current one ends.
func indexConfig() *pb.ParseWarcConfig {
	includePayload := false
	return &pb.ParseWarcConfig{
		IncludePayload:    &includePayload,
		ResponseBatchSize: 256,
	}
}

// [end-config]

// [start-index]
// Index streams archive through the server's ParseWarc call and returns one
// Entry per response, revisit or resource record, in file order.
func Index(ctx context.Context, client pb.WarcServiceClient, archive io.Reader) ([]Entry, error) {
	// Cancelling ctx cancels the call, on our side and on the server. We
	// do that on every way out of this function.
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()

	stream, err := client.ParseWarc(ctx)
	if err != nil {
		return nil, err
	}

	// The upload runs in its own goroutine while this one reads responses.
	// gRPC-Go allows exactly that: one goroutine calling Send and another
	// calling Recv on the same stream, at the same time.
	var sent atomic.Uint64
	uploadErr := make(chan error, 1)
	go func() {
		err := upload(stream, archive, &sent)
		uploadErr <- err
		if err != nil {
			// We couldn't read our own input. Cancel the call, or the
			// server would wait for the rest of the archive forever.
			cancel()
		}
	}()
	// [end-index]

	// [start-receive]
	var (
		entries []Entry
		pending *Entry // the last record we saw, still waiting for its length
		last    uint64 // where the last record the server could read begins
		seen    bool   // whether there was such a record at all
	)
	// boundary is called with the position of every record the server
	// tells us about. It ends the pending one there.
	boundary := func(pos uint64) error {
		if seen && pos <= last {
			return fmt.Errorf("record boundary at byte %d does not follow byte %d (compressed archives need one member or frame per record)", pos, last)
		}
		last, seen = pos, true
		if pending != nil {
			pending.Length = pos - pending.Offset
			entries = append(entries, *pending)
			pending = nil
		}
		return nil
	}

	for {
		resp, err := stream.Recv()
		if err == io.EOF {
			break // the server finished normally
		}
		if err != nil {
			// The call failed. If it was because our upload failed,
			// that's the more useful error to report.
			select {
			case upErr := <-uploadErr:
				if upErr != nil {
					return nil, upErr
				}
			default:
			}
			return nil, err
		}

		events := []*pb.ParseWarcResponse{resp}
		if batch := resp.GetBatch(); batch != nil {
			events = batch.GetItems()
		}

		for _, event := range events {
			switch kind := event.GetKind().(type) {
			case *pb.ParseWarcResponse_RecordStart:
				meta := kind.RecordStart.GetMetadata()
				if err := boundary(meta.GetStreamPos()); err != nil {
					return nil, err
				}
				switch {
				case !indexedTypes[meta.GetRecordType()]:
					pending = nil
				case meta.GetRecordDate() == nil:
					// No usable WARC-Date, so there is no capture time to
					// index this record under. Leave it out and say so.
					log.Printf("skipping record at byte %d: no valid WARC-Date", meta.GetStreamPos())
					pending = nil
				default:
					entry := entryFor(meta)
					pending = &entry
				}

			case *pb.ParseWarcResponse_RecordError:
				e := kind.RecordError
				if !e.GetRecoverable() {
					// A framing error carries no position of its own (the
					// server sends 0), so we say how far the readable part
					// of the archive went.
					if !seen {
						return nil, fmt.Errorf("archive is broken at its start: %s", e.GetMessage())
					}
					return nil, fmt.Errorf("archive is broken after the record at byte %d: %s", last, e.GetMessage())
				}
				// A skipped record still takes up space in the file, so
				// it's a boundary like any other.
				if err := boundary(e.GetStreamPos()); err != nil {
					return nil, err
				}

			case *pb.ParseWarcResponse_PayloadChunk, *pb.ParseWarcResponse_RecordEnd:
				// No payloads requested, and record_end carries nothing
				// we need for an index.
			}
		}
	}

	if err := <-uploadErr; err != nil {
		return nil, err
	}
	// The last record ends where the file ends.
	if err := boundary(sent.Load()); err != nil {
		return nil, err
	}
	return entries, nil
}

// [end-receive]

// [start-upload]
// upload sends the config, then the archive in chunks, then closes our side
// of the stream.
func upload(stream pb.WarcService_ParseWarcClient, archive io.Reader, sent *atomic.Uint64) error {
	err := stream.Send(&pb.ParseWarcRequest{
		Kind: &pb.ParseWarcRequest_Config{Config: indexConfig()},
	})
	if err != nil {
		return nil // the call already failed; Recv will say why
	}

	buf := make([]byte, 256<<10)
	for {
		n, readErr := archive.Read(buf)
		if n > 0 {
			// Send blocks while gRPC's flow-control window is full, so a
			// slow server slows this loop down instead of filling memory.
			// Send copies the data before returning, so reusing buf is safe.
			err := stream.Send(&pb.ParseWarcRequest{
				Kind: &pb.ParseWarcRequest_Chunk{Chunk: buf[:n]},
			})
			if err != nil {
				// io.EOF from Send means the server has ended the call,
				// for example after a fatal error in the archive. Recv
				// reports the details, so there's nothing to add here.
				return nil
			}
			sent.Add(uint64(n))
		}
		if readErr == io.EOF {
			return stream.CloseSend() // half-close: that was everything
		}
		if readErr != nil {
			return fmt.Errorf("reading archive: %w", readErr)
		}
	}
}

// [end-upload]

// [start-entry]
func entryFor(meta *pb.RecordMetadata) Entry {
	entry := Entry{
		URL:       header(meta.GetWarcHeaders(), "WARC-Target-URI"),
		Timestamp: meta.GetRecordDate().AsTime(),
		Mime:      meta.GetHttpContentType(),
		Offset:    meta.GetStreamPos(),
		// Most crawlers write "sha1:BASE32", and CDX files traditionally
		// store just the BASE32 part.
		Digest: strings.TrimPrefix(header(meta.GetWarcHeaders(), "WARC-Payload-Digest"), "sha1:"),
	}
	if status := meta.GetHttpHeaders().GetStatusLine(); status != nil {
		// "HTTP/1.1 200 OK" -> 200
		if parts := strings.Fields(string(status)); len(parts) > 1 {
			entry.Status, _ = strconv.Atoi(parts[1])
		}
	}
	if entry.Mime == "" && meta.GetRecordType() == pb.WarcRecordType_WARC_RECORD_TYPE_REVISIT {
		entry.Mime = "warc/revisit"
	}
	return entry
}

// header returns the first header with the given name, ignoring case.
// Header names and values are raw bytes as stored in the archive.
func header(block *pb.HeaderBlock, name string) string {
	for _, field := range block.GetFields() {
		if strings.EqualFold(string(field.GetName()), name) {
			return strings.TrimSpace(string(field.GetValue()))
		}
	}
	return ""
}

// [end-entry]
