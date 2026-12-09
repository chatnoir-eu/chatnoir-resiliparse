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

// A small, typed wrapper around fastwarc-grpc's ParseWarc call.
//
// parseWarc() uploads an archive from any readable stream and yields whole
// records as they come back, so callers can write
//
//     for await (const event of parseWarc(client, stream, config)) { ... }
//
// and never see the record_start / payload_chunk / record_end protocol.

import { fileURLToPath } from 'node:url';
import type { Readable } from 'node:stream';
import { once } from 'node:events';
import * as grpc from '@grpc/grpc-js';
import * as protoLoader from '@grpc/proto-loader';

import type { ProtoGrpcType } from './generated/warc_service.ts';
import type { WarcServiceClient } from './generated/fastwarc/v1/WarcService.ts';
import type { ParseWarcConfig } from './generated/fastwarc/v1/ParseWarcConfig.ts';
import type { ParseWarcRequest } from './generated/fastwarc/v1/ParseWarcRequest.ts';
import type { ParseWarcResponse__Output } from './generated/fastwarc/v1/ParseWarcResponse.ts';
import type { RecordMetadata__Output } from './generated/fastwarc/v1/RecordMetadata.ts';
import type { RecordError__Output } from './generated/fastwarc/v1/RecordError.ts';
import type { HeaderBlock__Output } from './generated/fastwarc/v1/HeaderBlock.ts';

export type { ParseWarcConfig, RecordMetadata__Output as RecordMetadata, WarcServiceClient };

// The proto files live in the server's crate. We load them at runtime from
// there, which is how @grpc/proto-loader works: no generated JavaScript, just
// the .proto files and (optionally) generated TypeScript types for them.
const PROTO_DIR = fileURLToPath(new URL('../../../proto', import.meta.url));

// [start-connect]
export function connect(address: string): WarcServiceClient {
  const definition = protoLoader.loadSync('fastwarc/v1/warc_service.proto', {
    includeDirs: [PROTO_DIR],
    // These four must match the flags given to proto-loader-gen-types in
    // package.json, or the generated types will lie about the data.
    longs: String, // uint64 fields arrive as decimal strings, not lossy numbers
    enums: String, // enum values arrive as their names
    defaults: true, // unset fields arrive as their default instead of undefined
    oneofs: true, // adds a `kind` field naming which oneof member is set
  });
  const proto = grpc.loadPackageDefinition(definition) as unknown as ProtoGrpcType;

  return new proto.fastwarc.v1.WarcService(address, grpc.credentials.createInsecure(), {
    // grpc-js refuses messages over 4 MiB by default. A batch of records can
    // be bigger than that, so allow what the server allows.
    'grpc.max_receive_message_length': 16 * 1024 * 1024,
  });
}
// [end-connect]

/** One record, reassembled from its record_start, payload_chunks and record_end. */
export interface WarcRecord {
  metadata: RecordMetadata__Output;
  /** The payload, if `collectPayload` was set. */
  payload?: Buffer;
  /** Number of payload bytes the server sent for this record. */
  payloadLength: number;
}

export type ParseEvent =
  | { type: 'record'; record: WarcRecord }
  | { type: 'error'; error: RecordError__Output };

export interface ParseOptions {
  /** Keep the payload bytes of every record. Off by default. */
  collectPayload?: boolean;
  /** Give up on the whole call at this point in time. */
  deadline?: Date;
}

// [start-parse]
export async function* parseWarc(
  client: WarcServiceClient,
  archive: Readable,
  config: ParseWarcConfig,
  options: ParseOptions = {},
): AsyncGenerator<ParseEvent> {
  const call = client.parseWarc({ deadline: options.deadline });

  // Aborted as soon as we stop reading responses, for whatever reason.
  const responsesDone = new AbortController();
  let uploadError: unknown;

  // The upload runs alongside the loop below that reads the responses.
  const upload = (async () => {
    // The first message carries the config...
    call.write({ config });
    // ...and every later one a chunk of the archive.
    for await (const chunk of archive) {
      // write() returns false when the call's send buffer is full. Then we
      // wait for 'drain' before reading more of the file. This is the whole
      // of flow control on the sending side, and it's what keeps a 1 GiB
      // upload from ending up in memory.
      if (!call.write({ chunk } satisfies ParseWarcRequest)) {
        await once(call, 'drain', { signal: responsesDone.signal });
      }
    }
    // Half-close: that was the whole archive.
    call.end();
  })().catch((error: unknown) => {
    if (responsesDone.signal.aborted) return; // we stopped on purpose
    // We couldn't read our own input. Cancel the call instead of leaving
    // the server waiting for bytes that will never come.
    uploadError = error;
    call.cancel();
  });
  // [end-parse]

  // [start-read]
  let open: { metadata: RecordMetadata__Output; chunks: Buffer[]; length: number; aborted: boolean } | null = null;
  let finished = false;

  try {
    // Iterating a gRPC stream with for-await reads one message at a time.
    // While our loop body (or the code consuming *our* generator) is busy,
    // grpc-js stops reading, and the server eventually stops sending.
    for await (const response of call as AsyncIterable<ParseWarcResponse__Output>) {
      // Batches carry the same events, just several per message.
      const events = response.kind === 'batch' ? response.batch!.items : [response];

      for (const event of events) {
        switch (event.kind) {
          case 'recordStart':
            open = { metadata: event.recordStart!.metadata!, chunks: [], length: 0, aborted: false };
            break;

          case 'payloadChunk': {
            const data = event.payloadChunk!.data;
            open!.length += data.length;
            if (options.collectPayload) open!.chunks.push(data);
            break;
          }

          case 'recordEnd':
            // A record that failed half way through is still closed with a
            // record_end. Its error has already been passed on.
            if (!open!.aborted) {
              yield {
                type: 'record',
                record: {
                  metadata: open!.metadata,
                  payload: options.collectPayload ? Buffer.concat(open!.chunks) : undefined,
                  payloadLength: open!.length,
                },
              };
            }
            open = null;
            break;

          case 'recordError':
            if (open) open.aborted = true;
            yield { type: 'error', error: event.recordError! };
            break;
        }
      }
    }
    finished = true;
  } catch (error) {
    // If we cancelled because the input failed, that's the error worth
    // reporting, not the CANCELLED status it caused.
    throw uploadError ?? error;
  } finally {
    responsesDone.abort();
    // We get here early if the caller stopped iterating (break, return or an
    // exception). Cancel the call so the server frees its parser slot right
    // away instead of when the deadline runs out.
    if (!finished) {
      call.cancel();
      archive.destroy();
    }
  }
  await upload;
  // [end-read]
}


// [start-headers]
/**
 * Looks up a header by name, ignoring case. Names and values are raw bytes,
 * exactly as stored in the archive; we decode values as UTF-8, which is right
 * for virtually all WARC headers and harmless for the rest.
 */
export function header(block: HeaderBlock__Output | null | undefined, name: string): string | undefined {
  const wanted = name.toLowerCase();
  const field = block?.fields.find((f) => f.name.toString('latin1').toLowerCase() === wanted);
  return field?.value.toString('utf8').trim();
}
// [end-headers]

/** "HTTP/1.1 404 Not Found" -> 404 */
export function httpStatus(metadata: RecordMetadata__Output): number | undefined {
  const line = metadata.httpHeaders?.statusLine?.toString('latin1');
  const code = line ? Number.parseInt(line.split(' ')[1] ?? '', 10) : NaN;
  return Number.isNaN(code) ? undefined : code;
}
