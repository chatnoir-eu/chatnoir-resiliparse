/*
 * Copyright 2026 Kristian Rickert
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package org.example.warcpipeline;

import com.fasterxml.jackson.annotation.JsonInclude;
import fastwarc.v1.Warc.WarcRecordType;
import fastwarc.v1.WarcServiceOuterClass.AutoDecode;
import fastwarc.v1.WarcServiceOuterClass.BuiltinFilter;
import fastwarc.v1.WarcServiceOuterClass.ParseWarcConfig;
import fastwarc.v1.WarcServiceOuterClass.RecordError;
import io.grpc.StatusRuntimeException;
import jakarta.servlet.http.HttpServletRequest;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.http.MediaType;
import org.springframework.http.ResponseEntity;
import org.springframework.util.unit.DataSize;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.servlet.mvc.method.annotation.StreamingResponseBody;
import tools.jackson.databind.json.JsonMapper;

/**
 * POST a WARC file to /analyze and get one JSON line back per web page, as
 * soon as that page has been parsed and analysed.
 */
@RestController
public class AnalyzeController {

    private static final Logger log = LoggerFactory.getLogger(AnalyzeController.class);
    private static final MediaType NDJSON = MediaType.parseMediaType("application/x-ndjson");

    private final WarcRecordStream warc;
    private final TextAnalyzer analyzer;
    private final JsonMapper json;
    private final long maxPayloadBytes;

    public AnalyzeController(WarcRecordStream warc, TextAnalyzer analyzer, JsonMapper json,
                             @Value("${warc-pipeline.max-payload-bytes}") DataSize maxPayload) {
        this.warc = warc;
        this.analyzer = analyzer;
        this.json = json;
        this.maxPayloadBytes = maxPayload.toBytes();
    }

    // [start-config]
    static ParseWarcConfig pagesOnly() {
        return ParseWarcConfig.newBuilder()
                // Only HTTP responses: no requests, metadata or warcinfo records.
                .addRecordTypes(WarcRecordType.WARC_RECORD_TYPE_RESPONSE)
                .addFilters(BuiltinFilter.BUILTIN_FILTER_IS_HTTP)
                // Undo chunked transfer encoding *and* gzip/brotli content
                // encoding, so Tika gets the bytes a browser would render.
                .setDecodeHttpPayload(AutoDecode.AUTO_DECODE_ALL)
                // Several events per gRPC message: fewer, larger messages are
                // cheaper when most pages are small.
                .setResponseBatchSize(64)
                .build();
    }
    // [end-config]

    // [start-endpoint]
    @PostMapping(path = "/analyze", consumes = MediaType.APPLICATION_OCTET_STREAM_VALUE)
    public ResponseEntity<StreamingResponseBody> analyze(HttpServletRequest request) {
        StreamingResponseBody body = out -> {
            try (InputStream archive = request.getInputStream()) {
                warc.parse(archive, pagesOnly(), maxPayloadBytes, new WarcRecordStream.Listener() {
                    @Override
                    public void onRecord(WarcRecord record) throws IOException {
                        try {
                            writeLine(out, analyzer.analyze(record));
                        } catch (Exception e) {
                            // One unreadable page shouldn't sink the archive.
                            log.warn("could not analyse {}", record.targetUri().orElse("?"), e);
                            writeLine(out, Problem.of(record, e));
                        }
                    }

                    @Override
                    public void onRecordError(RecordError error) throws IOException {
                        writeLine(out, Problem.of(error));
                    }
                });
            } catch (StatusRuntimeException e) {
                // The response is already streaming with a 200, so the only
                // way left to report a failed call is a last line.
                writeLine(out, Problem.of(e));
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        };
        return ResponseEntity.ok().contentType(NDJSON).body(body);
    }
    // [end-endpoint]

    private void writeLine(OutputStream out, Object value) throws IOException {
        out.write(json.writeValueAsBytes(value));
        out.write('\n');
        out.flush();
    }

    /** An error line in the NDJSON output. */
    @JsonInclude(JsonInclude.Include.NON_NULL)
    record Problem(String error, String uri, Long streamPos, Boolean recoverable) {

        static Problem of(WarcRecord record, Exception e) {
            return new Problem("analysis failed: " + e.getMessage(),
                    record.targetUri().orElse(null), record.metadata().getStreamPos(), true);
        }

        static Problem of(RecordError e) {
            // A recoverable error names the record it skipped. A framing
            // error has no position: the server sends 0, which we leave out.
            Long streamPos = e.getRecoverable() || e.getStreamPos() != 0 ? e.getStreamPos() : null;
            return new Problem(e.getMessage(), null, streamPos, e.getRecoverable());
        }

        static Problem of(StatusRuntimeException e) {
            return new Problem("gRPC " + e.getStatus().getCode() + ": " + e.getStatus().getDescription(),
                    null, null, false);
        }
    }
}
