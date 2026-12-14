package com.aikoql.client;

/**
 * SDK-11: the protocol/errors.json taxonomy plus the SDK-local codes, each
 * exported as a constant matching its string exactly. Branch on these,
 * never on message text. A server may send a code not listed here; it is
 * kept exactly as sent.
 */
public final class ErrorCodes {

    private ErrorCodes() {
    }

    public static final String AUTHENTICATION_FAILED = "AUTHENTICATION_FAILED";
    public static final String AUTHORIZATION_FAILED = "AUTHORIZATION_FAILED";
    public static final String NOT_FOUND = "NOT_FOUND";
    public static final String INVALID_ARGUMENT = "INVALID_ARGUMENT";
    public static final String INVALID_QUERY = "INVALID_QUERY";
    public static final String CONFLICT = "CONFLICT";
    public static final String VERSION_MISMATCH = "VERSION_MISMATCH";
    public static final String TIMEOUT = "TIMEOUT";
    public static final String CANCELLED = "CANCELLED";
    public static final String RESOURCE_EXHAUSTED = "RESOURCE_EXHAUSTED";
    public static final String UNAVAILABLE = "UNAVAILABLE";
    public static final String INTERNAL = "INTERNAL";
    public static final String PROTOCOL_ERROR = "PROTOCOL_ERROR";
    public static final String DATA_CORRUPTION = "DATA_CORRUPTION";
    public static final String UNKNOWN_ONTOLOGY_CONCEPT = "UNKNOWN_ONTOLOGY_CONCEPT";
    public static final String UNKNOWN_TOOL = "UNKNOWN_TOOL";
    public static final String ACCESS_DENIED = "ACCESS_DENIED";
    public static final String VALIDATION_ERROR = "VALIDATION_ERROR";
    public static final String VERSION_CONFLICT = "VERSION_CONFLICT";
    public static final String RATE_LIMITED = "RATE_LIMITED";
    public static final String RETRYABLE = "RETRYABLE";
    public static final String NOT_LEADER = "NOT_LEADER";
    public static final String COMPILE_ERROR = "COMPILE_ERROR";
    public static final String NOT_A_PROGRAM = "NOT_A_PROGRAM";
    public static final String FRAME_TOO_LARGE = "FRAME_TOO_LARGE";
}
