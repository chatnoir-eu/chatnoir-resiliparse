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

import static org.assertj.core.api.Assertions.assertThat;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.stream.Stream;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.boot.test.web.server.LocalServerPort;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.json.JsonMapper;

/**
 * Runs the whole pipeline against a real fastwarc-grpc server. Start one
 * first (see README.md); FASTWARC_TARGET says where it is.
 */
@SpringBootTest(webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT)
class AnalyzeEndpointIT {

    // The sample archives that ship with the Resiliparse repository.
    static final Path TEST_DATA = Path.of("../../../test-data");

    @LocalServerPort
    int port;

    final HttpClient http = HttpClient.newHttpClient();
    final JsonMapper json = JsonMapper.builder().build();

    List<JsonNode> post(String file) throws Exception {
        HttpRequest request = HttpRequest.newBuilder(URI.create("http://localhost:" + port + "/analyze"))
                .header("Content-Type", "application/octet-stream")
                .POST(HttpRequest.BodyPublishers.ofFile(TEST_DATA.resolve(file)))
                .build();
        HttpResponse<Stream<String>> response =
                http.send(request, HttpResponse.BodyHandlers.ofLines());
        assertThat(response.statusCode()).isEqualTo(200);
        assertThat(response.headers().firstValue("Content-Type")).hasValue("application/x-ndjson");
        return response.body().map(json::readTree).toList();
    }

    @ParameterizedTest
    @ValueSource(strings = {"warcfile.warc", "warcfile.warc.gz", "warcfile.warc.zst", "warcfile.warc.lz4"})
    void everyCompressionGivesTheSameSixteenPages(String file) throws Exception {
        List<JsonNode> lines = post(file);

        // warcfile.warc has 16 response records among its 50 records.
        assertThat(lines).hasSize(16);
        assertThat(lines).allSatisfy(line -> {
            assertThat(line.has("error")).as("error line: %s", line).isFalse();
            assertThat(line.get("uri").asString()).startsWith("http");
            assertThat(line.get("httpStatus").asInt()).isEqualTo(200);
        });
    }

    @Test
    void tikaAndOpenNlpDoTheirPart() throws Exception {
        List<JsonNode> lines = post("warcfile.warc.gz");

        JsonNode dutch = byUri(lines, "http://0900-hovenier.nl/gelderland/oosterbeek/");
        assertThat(dutch.get("title").asString()).isEqualTo("Hovenier in Oosterbeek nodig?");
        assertThat(dutch.get("language").asString()).isEqualTo("nld");

        // No charset in the HTTP headers: Tika has to detect windows-1252 itself.
        JsonNode german = byUri(lines, "http://06.live-radsport.ch/fahrerstatistik_801/Anthony_Ravard.html");
        assertThat(german.get("contentType").asString()).contains("windows-1252");
        assertThat(german.get("language").asString()).isEqualTo("deu");
    }

    @Test
    void brokenArchiveEndsWithAnErrorLine(@TempDir Path dir) throws Exception {
        // Not a WARC at all: the server rejects the very first header, and
        // that is a framing error, so nothing after it can be trusted.
        Path junk = Files.writeString(dir.resolve("junk.warc"), "this is not a web archive\n");
        HttpRequest request = HttpRequest.newBuilder(URI.create("http://localhost:" + port + "/analyze"))
                .header("Content-Type", "application/octet-stream")
                .POST(HttpRequest.BodyPublishers.ofFile(junk))
                .build();
        List<JsonNode> lines = http.send(request, HttpResponse.BodyHandlers.ofLines())
                .body().map(json::readTree).toList();

        assertThat(lines).hasSize(1);
        assertThat(lines.getFirst().get("error").asString()).isEqualTo("Invalid WARC header");
        assertThat(lines.getFirst().get("recoverable").asBoolean()).isFalse();
        // A framing error has no position, so the line must not claim byte 0.
        assertThat(lines.getFirst().has("streamPos")).isFalse();
    }

    static JsonNode byUri(List<JsonNode> lines, String uri) {
        return lines.stream()
                .filter(line -> uri.equals(line.path("uri").asString(null)))
                .findFirst()
                .orElseThrow(() -> new AssertionError("no line for " + uri));
    }
}
