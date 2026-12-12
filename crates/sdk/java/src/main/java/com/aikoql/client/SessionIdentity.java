package com.aikoql.client;

import java.util.List;

/**
 * The identity the server says a session runs as (SDK-07). {@code identitySource} is "token" when
 * the server assigned it from --tcp-token (TCP; a client cannot change it) and "client" when it is
 * the stdio caller's own. {@code runId} and {@code tenant} are null when unset.
 */
public record SessionIdentity(
        String agentId, String runId, String tenant, List<String> roles, String identitySource) {}
