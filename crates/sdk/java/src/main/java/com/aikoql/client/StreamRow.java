package com.aikoql.client;

/** SDK-10: one decoded row with its position (chunk order, then row
 * order). */
public record StreamRow(int chunk, int index, Json.Value row) {
}
