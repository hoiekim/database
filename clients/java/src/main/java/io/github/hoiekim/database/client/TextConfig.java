package io.github.hoiekim.database.client;

/** How a full-text index cuts its text into words. */
public enum TextConfig {
    /** Runs of letters and digits, lower-cased. */
    SIMPLE,
    /** The same, without common English words and endings. */
    ENGLISH;

    /** The number that stands for this configuration on the wire. */
    public int wire() {
        return ordinal();
    }
}
