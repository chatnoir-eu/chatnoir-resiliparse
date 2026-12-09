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

import java.io.IOException;
import java.io.InputStream;
import java.util.Objects;
import opennlp.tools.langdetect.Language;
import opennlp.tools.langdetect.LanguageDetectorModel;
import opennlp.tools.langdetect.ThreadSafeLanguageDetectorME;
import org.apache.tika.io.TikaInputStream;
import org.apache.tika.metadata.HttpHeaders;
import org.apache.tika.metadata.Metadata;
import org.apache.tika.metadata.TikaCoreProperties;
import org.apache.tika.parser.AutoDetectParser;
import org.apache.tika.parser.ParseContext;
import org.apache.tika.sax.BodyContentHandler;
import org.springframework.stereotype.Component;

/**
 * Turns a record's payload into text with Apache Tika, then asks Apache
 * OpenNLP what language it is in.
 */
@Component
public class TextAnalyzer {

    // Language detection gets slower with longer input and doesn't get much
    // better after a few thousand characters.
    private static final int LANGDETECT_CHARS = 10_000;

    private final AutoDetectParser tika = new AutoDetectParser();
    private final ThreadSafeLanguageDetectorME languages;

    // [start-models]
    public TextAnalyzer() throws IOException {
        // The model comes from Maven Central as an ordinary jar
        // (opennlp-models-langdetect), so it is just a classpath resource.
        languages = new ThreadSafeLanguageDetectorME(
                new LanguageDetectorModel(resource("/langdetect-183.bin")));
    }
    // [end-models]

    // [start-analyze]
    public AnalyzedDocument analyze(WarcRecord page) throws Exception {
        var meta = page.metadata();

        // Pass on what the HTTP response told us. Tika still sniffs the bytes,
        // but the declared type and charset help with short or odd pages.
        Metadata tikaMetadata = new Metadata();
        if (meta.hasHttpContentType()) {
            String contentType = meta.getHttpContentType();
            if (meta.hasHttpCharset()) {
                contentType += "; charset=" + meta.getHttpCharset();
            }
            tikaMetadata.set(TikaCoreProperties.CONTENT_TYPE_HINT, contentType);
        }

        // -1 lifts Tika's default 100k character limit. We already capped
        // the payload size when we buffered the record.
        BodyContentHandler text = new BodyContentHandler(-1);
        try (TikaInputStream in = TikaInputStream.get(page.payload())) {
            tika.parse(in, text, tikaMetadata, new ParseContext());
        }
        // Tika keeps the page's layout whitespace. For language detection
        // we want running text, so fold it into single spaces.
        String body = text.toString().replaceAll("\\s+", " ").strip();

        Language language = body.isEmpty()
                ? new Language("und", 0)
                : languages.predictLanguage(body.substring(0, Math.min(body.length(), LANGDETECT_CHARS)));

        return new AnalyzedDocument(
                page.targetUri().orElse(null),
                page.httpStatus().orElse(null),
                tikaMetadata.get(HttpHeaders.CONTENT_TYPE),
                tikaMetadata.get(TikaCoreProperties.TITLE),
                language.getLang(),
                language.getConfidence(),
                body.length(),
                page.truncated());
    }
    // [end-analyze]

    private static InputStream resource(String name) {
        return Objects.requireNonNull(TextAnalyzer.class.getResourceAsStream(name),
                () -> "model not on the classpath: " + name);
    }
}
