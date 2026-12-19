package com.aikoql.client;

import java.util.LinkedHashMap;
import java.util.Map;

/**
 * The fields of a source registration call (AIKOQL-001). Empty strings are left out. The options
 * carry the server's other settings (sample_limit, max_containers, timeout_secs, import_max_rows,
 * profile_max_bytes, exclude, reveal) and may not name a typed field.
 */
public final class SourceParams {
    String name;
    String kind;
    /** A reference: env:NAME or file:/path. A literal is refused before anything is sent. */
    String connection;
    String tenant;
    String database;
    Long expectedVersion;
    /** Update only: sends database: null, which clears the stored database. */
    boolean clearDatabase;
    final Map<String, Object> options = new LinkedHashMap<>();

    public SourceParams name(String v) { this.name = v; return this; }
    public SourceParams kind(String v) { this.kind = v; return this; }
    public SourceParams connection(String v) { this.connection = v; return this; }
    public SourceParams tenant(String v) { this.tenant = v; return this; }
    public SourceParams database(String v) { this.database = v; return this; }
    public SourceParams expectedVersion(long v) { this.expectedVersion = v; return this; }
    /** Clears the stored database (update only). */
    public SourceParams clearDatabase() { this.clearDatabase = true; return this; }
    /** Another server setting, e.g. option("sample_limit", 5). */
    public SourceParams option(String key, Object value) { this.options.put(key, value); return this; }

    /** The fields as the corpus spells them (the pin reads its inputs through this). */
    static SourceParams fromJson(Json.Value v) {
        SourceParams p = new SourceParams();
        if (!(v instanceof Json.Obj o)) return p;
        String s;
        if (!(s = str(o, "name")).isEmpty()) p.name = s;
        if (!(s = str(o, "kind")).isEmpty()) p.kind = s;
        if (o.fields.get("connection") instanceof Json.Str c) p.connection = c.v();
        if (!(s = str(o, "tenant")).isEmpty()) p.tenant = s;
        if (!(s = str(o, "database")).isEmpty()) p.database = s;
        if (o.fields.get("expected_version") instanceof Json.Num n) p.expectedVersion = (long) n.v();
        if (o.fields.get("clear_database") instanceof Json.Bool b) p.clearDatabase = b.v();
        if (o.fields.get("options") instanceof Json.Obj opts) p.options.putAll(opts.fields);
        return p;
    }

    private static String str(Json.Obj o, String key) {
        return o.fields.get(key) instanceof Json.Str s ? s.v() : "";
    }
}
