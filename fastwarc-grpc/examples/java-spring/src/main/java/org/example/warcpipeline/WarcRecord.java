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

import fastwarc.v1.Warc.HeaderBlock;
import fastwarc.v1.Warc.HeaderField;
import fastwarc.v1.Warc.RecordMetadata;
import java.nio.charset.StandardCharsets;
import java.util.Optional;

/**
 * One WARC record, put back together from the record_start, payload_chunk and
 * record_end messages the server streams for it.
 *
 * @param metadata  everything the server sent in record_start
 * @param payload   the record body (the HTTP body, for parsed HTTP records)
 * @param truncated true if the body was longer than we were willing to buffer
 */
public record WarcRecord(RecordMetadata metadata, byte[] payload, boolean truncated) {

    /** The WARC-Target-URI header, if the record has one. */
    // [start-header-lookup]
    public Optional<String> targetUri() {
        return header(metadata.getWarcHeaders(), "WARC-Target-URI");
    }

    /**
     * Header names and values arrive as raw bytes, exactly as they were
     * stored in the archive. WARC headers are ASCII in practice, but
     * nothing stops a crawler from writing something else, so decode
     * leniently and compare names case-insensitively, as HTTP does.
     */
    static Optional<String> header(HeaderBlock block, String name) {
        for (HeaderField field : block.getFieldsList()) {
            String fieldName = field.getName().toString(StandardCharsets.ISO_8859_1);
            if (fieldName.equalsIgnoreCase(name)) {
                return Optional.of(field.getValue().toString(StandardCharsets.UTF_8).trim());
            }
        }
        return Optional.empty();
    }
    // [end-header-lookup]

    /** The numeric HTTP status, e.g. 200, if this is a parsed HTTP response. */
    public Optional<Integer> httpStatus() {
        if (!metadata.hasHttpHeaders() || !metadata.getHttpHeaders().hasStatusLine()) {
            return Optional.empty();
        }
        // "HTTP/1.1 200 OK" -> 200
        String[] parts = metadata.getHttpHeaders().getStatusLine()
                .toString(StandardCharsets.ISO_8859_1).split(" ", 3);
        try {
            return parts.length > 1 ? Optional.of(Integer.parseInt(parts[1])) : Optional.empty();
        } catch (NumberFormatException e) {
            return Optional.empty();
        }
    }
}
