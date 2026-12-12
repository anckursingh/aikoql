package com.aikoql.client;

/** One tool as the server lists it (SDK-02): name, description and input JSON Schema. */
public record ToolInfo(String name, String description, Json.Value inputSchema) {}
