/*
 * Self-contained Canonical ABI WebAssembly guest implementing `grill-me`
 * for `world vanora:plugin/vanora-plugin@2.0.0`.
 *
 * Compiled with:
 *   clang --target=wasm32 -O2 -nostdlib -Wl,--no-entry -o core.wasm guest.c
 * and wrapped into a validated Component via `wit-component`.
 */

typedef unsigned char uint8_t;
typedef unsigned int uint32_t;
typedef int int32_t;
typedef __SIZE_TYPE__ size_t;

#define NULL ((void *)0)

#define ERR_INVALID_PARAMS 0
#define ERR_PERMISSION_DENIED 1
#define ERR_UNSUPPORTED 5
#define ERR_RUNTIME 7

#define MAX_TURNS_PER_CALL 20
#define MAX_SESSION_TURNS 256
#define MAX_SESSIONS 64

extern unsigned char __heap_base;

/* Imported host functions from `vanora:plugin/host@2.0.0`. */
__attribute__((import_module("vanora:plugin/host@2.0.0"), import_name("log")))
extern void host_log(const char *level_ptr, size_t level_len, const char *msg_ptr, size_t msg_len);

__attribute__((import_module("vanora:plugin/host@2.0.0"), import_name("fs-write")))
extern void host_fs_write(
    const char *path_ptr,
    size_t path_len,
    const uint8_t *content_ptr,
    size_t content_len,
    uint8_t *ret_area
);

/* Bump allocator backed by Wasm linear memory growth. */
static size_t heap_offset = 0;

static void mem_zero(void *dst, size_t n) {
    uint8_t *p = (uint8_t *)dst;
    for (size_t i = 0; i < n; i++) {
        p[i] = 0;
    }
}

static void mem_copy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
    }
}

static size_t c_strlen(const char *s) {
    size_t n = 0;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

static int slice_eq(const char *a, size_t a_len, const char *b) {
    size_t b_len = c_strlen(b);
    if (a_len != b_len) {
        return 0;
    }
    for (size_t i = 0; i < a_len; i++) {
        if (a[i] != b[i]) {
            return 0;
        }
    }
    return 1;
}

static int slices_equal(const char *a, size_t a_len, const char *b, size_t b_len) {
    if (a_len != b_len) {
        return 0;
    }
    for (size_t i = 0; i < a_len; i++) {
        if (a[i] != b[i]) {
            return 0;
        }
    }
    return 1;
}

__attribute__((export_name("cabi_realloc")))
void *cabi_realloc(void *old_ptr, size_t old_size, size_t align, size_t new_size) {
    if (heap_offset == 0) {
        heap_offset = (size_t)&__heap_base;
    }
    if (align == 0) {
        align = 1;
    }
    size_t aligned = (heap_offset + (align - 1)) & ~(align - 1);
    if (new_size == 0) {
        return (void *)align;
    }
    size_t needed = aligned + new_size;
    size_t current_bytes = __builtin_wasm_memory_size(0) * 65536u;
    if (needed > current_bytes) {
        size_t extra_bytes = needed - current_bytes;
        size_t extra_pages = (extra_bytes + 65535u) / 65536u;
        if (__builtin_wasm_memory_grow(0, extra_pages) == (size_t)-1) {
            __builtin_trap();
        }
    }
    heap_offset = needed;
    void *ptr = (void *)aligned;
    if (old_ptr != NULL && old_size > 0) {
        size_t to_copy = old_size < new_size ? old_size : new_size;
        mem_copy(ptr, old_ptr, to_copy);
    }
    return ptr;
}

static void *alloc_bytes(size_t n) {
    return cabi_realloc(NULL, 0, 4, n == 0 ? 1 : n);
}

typedef struct {
    char *ptr;
    size_t len;
    size_t cap;
} StrBuf;

static void sb_init(StrBuf *sb, size_t initial_cap) {
    if (initial_cap < 64) {
        initial_cap = 64;
    }
    sb->ptr = (char *)alloc_bytes(initial_cap);
    sb->len = 0;
    sb->cap = initial_cap;
}

static void sb_reserve(StrBuf *sb, size_t extra) {
    if (sb->len + extra <= sb->cap) {
        return;
    }
    size_t next_cap = sb->cap * 2;
    while (next_cap < sb->len + extra) {
        next_cap *= 2;
    }
    sb->ptr = (char *)cabi_realloc(sb->ptr, sb->len, 1, next_cap);
    sb->cap = next_cap;
}

static void sb_push_char(StrBuf *sb, char c) {
    sb_reserve(sb, 1);
    sb->ptr[sb->len++] = c;
}

static void sb_push_n(StrBuf *sb, const char *s, size_t n) {
    if (n == 0) {
        return;
    }
    sb_reserve(sb, n);
    mem_copy(sb->ptr + sb->len, s, n);
    sb->len += n;
}

static void sb_push_cstr(StrBuf *sb, const char *s) {
    sb_push_n(sb, s, c_strlen(s));
}

static void sb_push_u32(StrBuf *sb, uint32_t v) {
    char tmp[16];
    size_t i = 0;
    if (v == 0) {
        sb_push_char(sb, '0');
        return;
    }
    while (v > 0) {
        tmp[i++] = (char)('0' + (v % 10));
        v /= 10;
    }
    while (i > 0) {
        sb_push_char(sb, tmp[--i]);
    }
}

static void sb_push_json_str(StrBuf *sb, const char *s, size_t n) {
    static const char hex[] = "0123456789abcdef";
    sb_push_char(sb, '"');
    for (size_t i = 0; i < n; i++) {
        uint8_t ch = (uint8_t)s[i];
        switch (ch) {
            case '"': sb_push_cstr(sb, "\\\""); break;
            case '\\': sb_push_cstr(sb, "\\\\"); break;
            case '\b': sb_push_cstr(sb, "\\b"); break;
            case '\f': sb_push_cstr(sb, "\\f"); break;
            case '\n': sb_push_cstr(sb, "\\n"); break;
            case '\r': sb_push_cstr(sb, "\\r"); break;
            case '\t': sb_push_cstr(sb, "\\t"); break;
            default:
                if (ch < 0x20) {
                    sb_push_cstr(sb, "\\u00");
                    sb_push_char(sb, hex[(ch >> 4) & 0xf]);
                    sb_push_char(sb, hex[ch & 0xf]);
                } else {
                    sb_push_char(sb, (char)ch);
                }
                break;
        }
    }
    sb_push_char(sb, '"');
}

typedef struct {
    const char *ptr;
    size_t len;
} StrSlice;

static int is_ws(char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r';
}

static StrSlice trim_slice(const char *ptr, size_t len) {
    size_t start = 0;
    while (start < len && is_ws(ptr[start])) {
        start++;
    }
    size_t end = len;
    while (end > start && is_ws(ptr[end - 1])) {
        end--;
    }
    StrSlice out;
    out.ptr = ptr + start;
    out.len = end - start;
    return out;
}

static StrSlice dup_slice(StrSlice s) {
    char *buf = (char *)alloc_bytes(s.len == 0 ? 1 : s.len);
    if (s.len > 0) {
        mem_copy(buf, s.ptr, s.len);
    }
    StrSlice out;
    out.ptr = buf;
    out.len = s.len;
    return out;
}

/* Return area shared across Canonical ABI guest exports (single-threaded Wasm instance). */
static __attribute__((aligned(4))) uint8_t ret_area[64];

static int32_t write_ok_str(const char *ptr, size_t len) {
    mem_zero(ret_area, 16);
    ret_area[0] = 0;
    *(int32_t *)(ret_area + 4) = (int32_t)(size_t)ptr;
    *(int32_t *)(ret_area + 8) = (int32_t)len;
    return (int32_t)(size_t)ret_area;
}

static int32_t write_ok_cstr(const char *s) {
    size_t len = c_strlen(s);
    char *copy = (char *)alloc_bytes(len);
    mem_copy(copy, s, len);
    return write_ok_str(copy, len);
}

static int32_t write_err(uint8_t code, const char *ptr, size_t len) {
    char *copy = (char *)alloc_bytes(len);
    if (len > 0) {
        mem_copy(copy, ptr, len);
    }
    mem_zero(ret_area, 16);
    ret_area[0] = 1;
    ret_area[4] = code;
    *(int32_t *)(ret_area + 8) = (int32_t)(size_t)copy;
    *(int32_t *)(ret_area + 12) = (int32_t)len;
    return (int32_t)(size_t)ret_area;
}

static int32_t write_err_cstr(uint8_t code, const char *s) {
    return write_err(code, s, c_strlen(s));
}

static void log_info_str(const char *prefix, const char *arg, size_t arg_len) {
    StrBuf sb;
    sb_init(&sb, c_strlen(prefix) + arg_len + 8);
    sb_push_cstr(&sb, prefix);
    sb_push_n(&sb, arg, arg_len);
    host_log("info", 4, sb.ptr, sb.len);
}

/* ---------------- Minimal Recursive JSON DOM ---------------- */

typedef enum {
    J_NULL = 0,
    J_BOOL = 1,
    J_NUMBER = 2,
    J_STRING = 3,
    J_ARRAY = 4,
    J_OBJECT = 5
} JsonKind;

typedef struct JsonVal JsonVal;

typedef struct {
    StrSlice key;
    JsonVal *val;
} JsonField;

struct JsonVal {
    JsonKind kind;
    StrSlice str;
    JsonVal **items;
    size_t item_count;
    JsonField *fields;
    size_t field_count;
};

typedef struct {
    const char *src;
    size_t len;
    size_t pos;
    int error;
} JsonParser;

static void jp_skip_ws(JsonParser *p) {
    while (p->pos < p->len && is_ws(p->src[p->pos])) {
        p->pos++;
    }
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

static int jp_parse_string_raw(JsonParser *p, StrSlice *out) {
    if (p->pos >= p->len || p->src[p->pos] != '"') {
        p->error = 1;
        return 0;
    }
    p->pos++;
    StrBuf sb;
    sb_init(&sb, 64);
    while (p->pos < p->len) {
        char ch = p->src[p->pos++];
        if (ch == '"') {
            out->ptr = sb.ptr;
            out->len = sb.len;
            return 1;
        }
        if ((uint8_t)ch < 0x20) {
            p->error = 1;
            return 0;
        }
        if (ch == '\\') {
            if (p->pos >= p->len) {
                p->error = 1;
                return 0;
            }
            char esc = p->src[p->pos++];
            switch (esc) {
                case '"': sb_push_char(&sb, '"'); break;
                case '\\': sb_push_char(&sb, '\\'); break;
                case '/': sb_push_char(&sb, '/'); break;
                case 'b': sb_push_char(&sb, '\b'); break;
                case 'f': sb_push_char(&sb, '\f'); break;
                case 'n': sb_push_char(&sb, '\n'); break;
                case 'r': sb_push_char(&sb, '\r'); break;
                case 't': sb_push_char(&sb, '\t'); break;
                case 'u': {
                    if (p->pos + 4 > p->len) {
                        p->error = 1;
                        return 0;
                    }
                    int d0 = hex_val(p->src[p->pos]);
                    int d1 = hex_val(p->src[p->pos + 1]);
                    int d2 = hex_val(p->src[p->pos + 2]);
                    int d3 = hex_val(p->src[p->pos + 3]);
                    if (d0 < 0 || d1 < 0 || d2 < 0 || d3 < 0) {
                        p->error = 1;
                        return 0;
                    }
                    p->pos += 4;
                    uint32_t cp = (uint32_t)((d0 << 12) | (d1 << 8) | (d2 << 4) | d3);
                    if (cp < 0x80) {
                        sb_push_char(&sb, (char)cp);
                    } else if (cp < 0x800) {
                        sb_push_char(&sb, (char)(0xC0 | (cp >> 6)));
                        sb_push_char(&sb, (char)(0x80 | (cp & 0x3F)));
                    } else {
                        sb_push_char(&sb, (char)(0xE0 | (cp >> 12)));
                        sb_push_char(&sb, (char)(0x80 | ((cp >> 6) & 0x3F)));
                        sb_push_char(&sb, (char)(0x80 | (cp & 0x3F)));
                    }
                    break;
                }
                default:
                    p->error = 1;
                    return 0;
            }
        } else {
            sb_push_char(&sb, ch);
        }
    }
    p->error = 1;
    return 0;
}

static JsonVal *jp_parse_value(JsonParser *p);

static JsonVal *alloc_jval(JsonKind kind) {
    JsonVal *v = (JsonVal *)alloc_bytes(sizeof(JsonVal));
    mem_zero(v, sizeof(JsonVal));
    v->kind = kind;
    return v;
}

static JsonVal *jp_parse_array(JsonParser *p) {
    p->pos++; /* skip '[' */
    jp_skip_ws(p);
    JsonVal *arr = alloc_jval(J_ARRAY);
    if (p->pos < p->len && p->src[p->pos] == ']') {
        p->pos++;
        return arr;
    }
    size_t cap = 8;
    arr->items = (JsonVal **)alloc_bytes(cap * sizeof(JsonVal *));
    while (p->pos < p->len) {
        JsonVal *elem = jp_parse_value(p);
        if (!elem) return NULL;
        if (arr->item_count == cap) {
            size_t next_cap = cap * 2;
            arr->items = (JsonVal **)cabi_realloc(
                arr->items,
                cap * sizeof(JsonVal *),
                4,
                next_cap * sizeof(JsonVal *)
            );
            cap = next_cap;
        }
        arr->items[arr->item_count++] = elem;
        jp_skip_ws(p);
        if (p->pos < p->len && p->src[p->pos] == ',') {
            p->pos++;
            jp_skip_ws(p);
            continue;
        }
        if (p->pos < p->len && p->src[p->pos] == ']') {
            p->pos++;
            return arr;
        }
        break;
    }
    p->error = 1;
    return NULL;
}

static JsonVal *jp_parse_object(JsonParser *p) {
    p->pos++; /* skip '{' */
    jp_skip_ws(p);
    JsonVal *obj = alloc_jval(J_OBJECT);
    if (p->pos < p->len && p->src[p->pos] == '}') {
        p->pos++;
        return obj;
    }
    size_t cap = 8;
    obj->fields = (JsonField *)alloc_bytes(cap * sizeof(JsonField));
    while (p->pos < p->len) {
        StrSlice key;
        if (!jp_parse_string_raw(p, &key)) return NULL;
        jp_skip_ws(p);
        if (p->pos >= p->len || p->src[p->pos] != ':') {
            p->error = 1;
            return NULL;
        }
        p->pos++;
        JsonVal *val = jp_parse_value(p);
        if (!val) return NULL;
        if (obj->field_count == cap) {
            size_t next_cap = cap * 2;
            obj->fields = (JsonField *)cabi_realloc(
                obj->fields,
                cap * sizeof(JsonField),
                4,
                next_cap * sizeof(JsonField)
            );
            cap = next_cap;
        }
        obj->fields[obj->field_count].key = key;
        obj->fields[obj->field_count].val = val;
        obj->field_count++;
        jp_skip_ws(p);
        if (p->pos < p->len && p->src[p->pos] == ',') {
            p->pos++;
            jp_skip_ws(p);
            continue;
        }
        if (p->pos < p->len && p->src[p->pos] == '}') {
            p->pos++;
            return obj;
        }
        break;
    }
    p->error = 1;
    return NULL;
}

static int jp_match_lit(JsonParser *p, const char *lit) {
    size_t n = c_strlen(lit);
    if (p->pos + n > p->len) return 0;
    for (size_t i = 0; i < n; i++) {
        if (p->src[p->pos + i] != lit[i]) return 0;
    }
    p->pos += n;
    return 1;
}

static JsonVal *jp_parse_number(JsonParser *p) {
    size_t start = p->pos;
    if (p->pos < p->len && p->src[p->pos] == '-') p->pos++;
    if (p->pos >= p->len || p->src[p->pos] < '0' || p->src[p->pos] > '9') {
        p->error = 1;
        return NULL;
    }
    while (p->pos < p->len && p->src[p->pos] >= '0' && p->src[p->pos] <= '9') p->pos++;
    if (p->pos < p->len && p->src[p->pos] == '.') {
        p->pos++;
        if (p->pos >= p->len || p->src[p->pos] < '0' || p->src[p->pos] > '9') {
            p->error = 1;
            return NULL;
        }
        while (p->pos < p->len && p->src[p->pos] >= '0' && p->src[p->pos] <= '9') p->pos++;
    }
    if (p->pos < p->len && (p->src[p->pos] == 'e' || p->src[p->pos] == 'E')) {
        p->pos++;
        if (p->pos < p->len && (p->src[p->pos] == '+' || p->src[p->pos] == '-')) p->pos++;
        if (p->pos >= p->len || p->src[p->pos] < '0' || p->src[p->pos] > '9') {
            p->error = 1;
            return NULL;
        }
        while (p->pos < p->len && p->src[p->pos] >= '0' && p->src[p->pos] <= '9') p->pos++;
    }
    JsonVal *num = alloc_jval(J_NUMBER);
    num->str.ptr = p->src + start;
    num->str.len = p->pos - start;
    return num;
}

static JsonVal *jp_parse_value(JsonParser *p) {
    jp_skip_ws(p);
    if (p->pos >= p->len) {
        p->error = 1;
        return NULL;
    }
    char ch = p->src[p->pos];
    if (ch == '{') return jp_parse_object(p);
    if (ch == '[') return jp_parse_array(p);
    if (ch == '"') {
        JsonVal *v = alloc_jval(J_STRING);
        if (!jp_parse_string_raw(p, &v->str)) return NULL;
        return v;
    }
    if (ch == 't' && jp_match_lit(p, "true")) return alloc_jval(J_BOOL);
    if (ch == 'f' && jp_match_lit(p, "false")) return alloc_jval(J_BOOL);
    if (ch == 'n' && jp_match_lit(p, "null")) return alloc_jval(J_NULL);
    if (ch == '-' || (ch >= '0' && ch <= '9')) return jp_parse_number(p);
    p->error = 1;
    return NULL;
}

static JsonVal *parse_json_doc(const char *ptr, size_t len) {
    StrSlice trimmed = trim_slice(ptr, len);
    if (trimmed.len == 0) {
        return alloc_jval(J_OBJECT);
    }
    JsonParser p;
    p.src = trimmed.ptr;
    p.len = trimmed.len;
    p.pos = 0;
    p.error = 0;
    JsonVal *v = jp_parse_value(&p);
    if (!v || p.error) return NULL;
    jp_skip_ws(&p);
    if (p.pos != p.len) return NULL;
    return v;
}

static JsonVal *jobj_get(JsonVal *obj, const char *key) {
    if (!obj || obj->kind != J_OBJECT) return NULL;
    for (size_t i = 0; i < obj->field_count; i++) {
        if (slice_eq(obj->fields[i].key.ptr, obj->fields[i].key.len, key)) {
            return obj->fields[i].val;
        }
    }
    return NULL;
}

/* ---------------- Grill-Me Session State ---------------- */

typedef struct {
    StrSlice question;
    StrSlice recommended_answer;
    StrSlice user_answer;
    StrSlice decision_status;
    StrSlice notes;
} GrillTurn;

typedef struct {
    int in_use;
    StrSlice session_id;
    StrSlice plan;
    GrillTurn turns[MAX_SESSION_TURNS];
    size_t turn_count;
} SessionState;

static SessionState sessions[MAX_SESSIONS];

static SessionState *find_or_create_session(const char *id_ptr, size_t id_len) {
    for (size_t i = 0; i < MAX_SESSIONS; i++) {
        if (sessions[i].in_use &&
            slices_equal(sessions[i].session_id.ptr, sessions[i].session_id.len, id_ptr, id_len)) {
            return &sessions[i];
        }
    }
    for (size_t i = 0; i < MAX_SESSIONS; i++) {
        if (!sessions[i].in_use) {
            mem_zero(&sessions[i], sizeof(SessionState));
            sessions[i].in_use = 1;
            StrSlice raw_id = { id_ptr, id_len };
            sessions[i].session_id = dup_slice(raw_id);
            return &sessions[i];
        }
    }
    return &sessions[0];
}

static void delete_session(const char *id_ptr, size_t id_len) {
    for (size_t i = 0; i < MAX_SESSIONS; i++) {
        if (sessions[i].in_use &&
            slices_equal(sessions[i].session_id.ptr, sessions[i].session_id.len, id_ptr, id_len)) {
            mem_zero(&sessions[i], sizeof(SessionState));
        }
    }
}

/* ---------------- Grill-Me Business Logic ---------------- */

static const char REGISTRATION_JSON[] =
    "{"
    "\"tools\":["
    "{\"name\":\"grill_record_turns\",\"label\":\"Grill Record Turns\","
    "\"description\":\"Record one or more /grill-me questions and explicit user answers for the current session.\","
    "\"parameters\":{\"type\":\"object\",\"properties\":{\"turns\":{\"type\":\"array\",\"minItems\":1,\"maxItems\":20,"
    "\"items\":{\"type\":\"object\",\"properties\":{\"question\":{\"type\":\"string\"},\"recommendedAnswer\":{\"type\":\"string\"},"
    "\"userAnswer\":{\"type\":\"string\"},\"decisionStatus\":{\"type\":\"string\",\"enum\":[\"resolved\",\"open\",\"needs-codebase-check\"]},"
    "\"notes\":{\"type\":\"string\"}},\"required\":[\"question\",\"recommendedAnswer\",\"decisionStatus\"],\"additionalProperties\":false}}},"
    "\"required\":[\"turns\"],\"additionalProperties\":false},\"executionMode\":\"sequential\"},"
    "{\"name\":\"grill_save_results\",\"label\":\"Grill Save Results\","
    "\"description\":\"Save the current /grill-me interview as Markdown inside the session working directory.\","
    "\"parameters\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"summary\":{\"type\":\"string\"},"
    "\"agreedDecisions\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"openRisks\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},"
    "\"nextDecisionNeeded\":{\"type\":\"string\"}},\"additionalProperties\":false},\"executionMode\":\"sequential\"}"
    "],"
    "\"commands\":[{\"name\":\"grill-me\",\"description\":\"Start a chat-driven design interview.\",\"argumentHint\":\"[plan or goal]\"}],"
    "\"events\":[\"session_start\",\"session_shutdown\"],"
    "\"seams\":[],"
    "\"tuiPanels\":[]"
    "}";

static int is_valid_status(StrSlice s) {
    return slice_eq(s.ptr, s.len, "resolved") ||
           slice_eq(s.ptr, s.len, "open") ||
           slice_eq(s.ptr, s.len, "needs-codebase-check");
}

static const char *validate_output_path(StrSlice path) {
    if (path.len == 0) {
        return "path must not be empty";
    }
    for (size_t i = 0; i < path.len; i++) {
        if (path.ptr[i] == '\0') {
            return "path must not contain NUL";
        }
    }
    int is_alpha0 = (path.ptr[0] >= 'a' && path.ptr[0] <= 'z') ||
                    (path.ptr[0] >= 'A' && path.ptr[0] <= 'Z');
    if (path.ptr[0] == '/' || path.ptr[0] == '\\' ||
        (path.len >= 3 && is_alpha0 && path.ptr[1] == ':' &&
         (path.ptr[2] == '/' || path.ptr[2] == '\\'))) {
        return "path must be relative to the session working directory";
    }
    size_t seg_start = 0;
    for (size_t i = 0; i <= path.len; i++) {
        if (i == path.len || path.ptr[i] == '/' || path.ptr[i] == '\\') {
            size_t seg_len = i - seg_start;
            if (seg_len == 2 && path.ptr[seg_start] == '.' && path.ptr[seg_start + 1] == '.') {
                return "path must not contain '..'";
            }
            seg_start = i + 1;
        }
    }
    return NULL;
}

static int req_trimmed_field(JsonVal *obj, const char *key, StrSlice *out) {
    JsonVal *v = jobj_get(obj, key);
    if (!v || v->kind != J_STRING) return 0;
    StrSlice t = trim_slice(v->str.ptr, v->str.len);
    if (t.len == 0) return 0;
    *out = dup_slice(t);
    return 1;
}

static int opt_trimmed_field(JsonVal *obj, const char *key, StrSlice *out) {
    JsonVal *v = jobj_get(obj, key);
    if (!v || v->kind == J_NULL) {
        out->ptr = "";
        out->len = 0;
        return 1;
    }
    if (v->kind != J_STRING) return 0;
    StrSlice t = trim_slice(v->str.ptr, v->str.len);
    *out = dup_slice(t);
    return 1;
}

static int32_t handle_record_turns(
    const char *input_ptr,
    size_t input_len,
    const char *sid_ptr,
    size_t sid_len
) {
    JsonVal *root = parse_json_doc(input_ptr, input_len);
    if (!root || root->kind != J_OBJECT) {
        return write_err_cstr(ERR_INVALID_PARAMS, "invalid tool input JSON");
    }
    JsonVal *turns_val = jobj_get(root, "turns");
    if (!turns_val || turns_val->kind != J_ARRAY) {
        return write_err_cstr(ERR_INVALID_PARAMS, "turns must be an array");
    }
    if (turns_val->item_count < 1 || turns_val->item_count > MAX_TURNS_PER_CALL) {
        return write_err_cstr(ERR_INVALID_PARAMS, "turns must contain 1-20 entries");
    }

    GrillTurn staged[MAX_TURNS_PER_CALL];
    for (size_t i = 0; i < turns_val->item_count; i++) {
        JsonVal *item = turns_val->items[i];
        if (!item || item->kind != J_OBJECT) {
            return write_err_cstr(ERR_INVALID_PARAMS, "turn entry must be an object");
        }
        if (!req_trimmed_field(item, "question", &staged[i].question)) {
            return write_err_cstr(ERR_INVALID_PARAMS, "question must be a non-empty string");
        }
        if (!req_trimmed_field(item, "recommendedAnswer", &staged[i].recommended_answer)) {
            return write_err_cstr(ERR_INVALID_PARAMS, "recommendedAnswer must be a non-empty string");
        }
        if (!req_trimmed_field(item, "decisionStatus", &staged[i].decision_status)) {
            return write_err_cstr(ERR_INVALID_PARAMS, "decisionStatus must be a non-empty string");
        }
        if (!is_valid_status(staged[i].decision_status)) {
            return write_err_cstr(
                ERR_INVALID_PARAMS,
                "decisionStatus must be one of resolved, open, needs-codebase-check"
            );
        }
        if (!opt_trimmed_field(item, "userAnswer", &staged[i].user_answer)) {
            return write_err_cstr(ERR_INVALID_PARAMS, "userAnswer must be a string");
        }
        if (slice_eq(staged[i].decision_status.ptr, staged[i].decision_status.len, "resolved") &&
            staged[i].user_answer.len == 0) {
            return write_err_cstr(ERR_INVALID_PARAMS, "userAnswer is required for resolved turns");
        }
        if (!opt_trimmed_field(item, "notes", &staged[i].notes)) {
            return write_err_cstr(ERR_INVALID_PARAMS, "notes must be a string");
        }
    }

    SessionState *session = find_or_create_session(sid_ptr, sid_len);
    for (size_t i = 0; i < turns_val->item_count; i++) {
        if (session->turn_count < MAX_SESSION_TURNS) {
            session->turns[session->turn_count++] = staged[i];
        }
    }

    uint32_t recorded = (uint32_t)turns_val->item_count;
    uint32_t total = (uint32_t)session->turn_count;
    log_info_str("grill-me recorded turn(s) for ", sid_ptr, sid_len);

    StrBuf msg;
    sb_init(&msg, 96);
    sb_push_cstr(&msg, "Recorded ");
    sb_push_u32(&msg, recorded);
    sb_push_cstr(&msg, " turn(s); ");
    sb_push_u32(&msg, total);
    sb_push_cstr(&msg, " total for this session.");

    StrBuf out;
    sb_init(&out, 256);
    sb_push_cstr(&out, "{\"content\":");
    sb_push_json_str(&out, msg.ptr, msg.len);
    sb_push_cstr(&out, ",\"details\":{\"sessionId\":");
    sb_push_json_str(&out, sid_ptr, sid_len);
    sb_push_cstr(&out, ",\"recorded\":");
    sb_push_u32(&out, recorded);
    sb_push_cstr(&out, ",\"total\":");
    sb_push_u32(&out, total);
    sb_push_cstr(&out, "}}");
    return write_ok_str(out.ptr, out.len);
}

static int append_string_list_section(
    StrBuf *md,
    JsonVal *options,
    const char *key,
    const char *heading
) {
    JsonVal *arr = jobj_get(options, key);
    if (!arr || arr->kind == J_NULL) {
        return 1;
    }
    if (arr->kind != J_ARRAY) {
        return 0;
    }
    size_t non_empty = 0;
    for (size_t i = 0; i < arr->item_count; i++) {
        if (!arr->items[i] || arr->items[i]->kind != J_STRING) return 0;
        StrSlice t = trim_slice(arr->items[i]->str.ptr, arr->items[i]->str.len);
        if (t.len > 0) non_empty++;
    }
    if (non_empty > 0) {
        sb_push_cstr(md, heading);
        sb_push_cstr(md, "\n\n");
        for (size_t i = 0; i < arr->item_count; i++) {
            StrSlice t = trim_slice(arr->items[i]->str.ptr, arr->items[i]->str.len);
            if (t.len > 0) {
                sb_push_cstr(md, "- ");
                sb_push_n(md, t.ptr, t.len);
                sb_push_char(md, '\n');
            }
        }
        sb_push_char(md, '\n');
    }
    return 1;
}

static int32_t handle_save_results(
    const char *input_ptr,
    size_t input_len,
    const char *sid_ptr,
    size_t sid_len
) {
    JsonVal *options = parse_json_doc(input_ptr, input_len);
    if (!options || options->kind != J_OBJECT) {
        return write_err_cstr(ERR_INVALID_PARAMS, "invalid tool input JSON");
    }

    StrSlice req_path = { "GRILL-ME.md", 11 };
    JsonVal *path_val = jobj_get(options, "path");
    if (path_val && path_val->kind != J_NULL) {
        if (path_val->kind != J_STRING) {
            return write_err_cstr(ERR_INVALID_PARAMS, "path must be a string");
        }
        StrSlice t = trim_slice(path_val->str.ptr, path_val->str.len);
        if (t.len > 0) {
            req_path = t;
        }
    }
    const char *path_err = validate_output_path(req_path);
    if (path_err != NULL) {
        return write_err_cstr(ERR_INVALID_PARAMS, path_err);
    }

    StrSlice summary;
    StrSlice next_decision;
    if (!opt_trimmed_field(options, "summary", &summary)) {
        return write_err_cstr(ERR_INVALID_PARAMS, "summary must be a string");
    }
    if (!opt_trimmed_field(options, "nextDecisionNeeded", &next_decision)) {
        return write_err_cstr(ERR_INVALID_PARAMS, "nextDecisionNeeded must be a string");
    }

    SessionState *session = find_or_create_session(sid_ptr, sid_len);
    StrBuf md;
    sb_init(&md, 1024);
    sb_push_cstr(&md, "# Grill Me Results\n\n## Plan\n\n");
    if (session->plan.len == 0) {
        sb_push_cstr(&md, "_(none recorded)_");
    } else {
        sb_push_n(&md, session->plan.ptr, session->plan.len);
    }
    sb_push_cstr(&md, "\n\n");

    if (summary.len > 0) {
        sb_push_cstr(&md, "## Shared Understanding\n\n");
        sb_push_n(&md, summary.ptr, summary.len);
        sb_push_cstr(&md, "\n\n");
    }

    sb_push_cstr(&md, "## Questions and Answers\n\n");
    if (session->turn_count == 0) {
        sb_push_cstr(&md, "_(No turns recorded.)_\n\n");
    } else {
        for (size_t i = 0; i < session->turn_count; i++) {
            GrillTurn *t = &session->turns[i];
            sb_push_cstr(&md, "### ");
            sb_push_u32(&md, (uint32_t)(i + 1));
            sb_push_cstr(&md, ". ");
            sb_push_n(&md, t->question.ptr, t->question.len);
            sb_push_cstr(&md, "\n\n**Recommended answer:** ");
            if (t->recommended_answer.len == 0) {
                sb_push_cstr(&md, "_(none)_");
            } else {
                sb_push_n(&md, t->recommended_answer.ptr, t->recommended_answer.len);
            }
            sb_push_cstr(&md, "\n\n**User answer:** ");
            if (t->user_answer.len == 0) {
                sb_push_cstr(&md, "_(not recorded)_");
            } else {
                sb_push_n(&md, t->user_answer.ptr, t->user_answer.len);
            }
            sb_push_cstr(&md, "\n\n**Status:** ");
            sb_push_n(&md, t->decision_status.ptr, t->decision_status.len);
            sb_push_cstr(&md, "\n\n");
            if (t->notes.len > 0) {
                sb_push_cstr(&md, "**Notes:** ");
                sb_push_n(&md, t->notes.ptr, t->notes.len);
                sb_push_cstr(&md, "\n\n");
            }
        }
    }

    if (!append_string_list_section(&md, options, "agreedDecisions", "## Agreed Decisions")) {
        return write_err_cstr(ERR_INVALID_PARAMS, "agreedDecisions must be an array of strings");
    }
    if (!append_string_list_section(&md, options, "openRisks", "## Open Risks")) {
        return write_err_cstr(ERR_INVALID_PARAMS, "openRisks must be an array of strings");
    }
    if (next_decision.len > 0) {
        sb_push_cstr(&md, "## Next Decision Needed\n\n");
        sb_push_n(&md, next_decision.ptr, next_decision.len);
        sb_push_cstr(&md, "\n\n");
    }

    /* Strip trailing extra newline to match `lines.join("\n")` where last element is `""`. */
    if (md.len > 0 && md.ptr[md.len - 1] == '\n') {
        md.len--;
    }

    __attribute__((aligned(4))) uint8_t fs_ret[16];
    mem_zero(fs_ret, 16);
    host_fs_write(req_path.ptr, req_path.len, (const uint8_t *)md.ptr, md.len, fs_ret);
    if (fs_ret[0] != 0) {
        uint8_t err_code = fs_ret[4];
        const char *err_ptr = (const char *)(size_t)(*(uint32_t *)(fs_ret + 8));
        size_t err_len = (size_t)(*(uint32_t *)(fs_ret + 12));
        return write_err(err_code, err_ptr, err_len);
    }

    const char *written_ptr = (const char *)(size_t)(*(uint32_t *)(fs_ret + 4));
    size_t written_len = (size_t)(*(uint32_t *)(fs_ret + 8));
    StrSlice written = { written_ptr, written_len };
    StrSlice trimmed_written = trim_slice(written_ptr, written_len);
    if (trimmed_written.len > 0 && trimmed_written.ptr[0] == '{') {
        JsonVal *wdoc = parse_json_doc(trimmed_written.ptr, trimmed_written.len);
        JsonVal *pfield = jobj_get(wdoc, "path");
        if (pfield && pfield->kind == J_STRING) {
            written = pfield->str;
        }
    }

    log_info_str("grill-me saved ", written.ptr, written.len);

    StrBuf content_msg;
    sb_init(&content_msg, 64 + written.len);
    sb_push_cstr(&content_msg, "Saved grill results to ");
    sb_push_n(&content_msg, written.ptr, written.len);

    StrBuf out;
    sb_init(&out, 192 + written.len * 2);
    sb_push_cstr(&out, "{\"content\":");
    sb_push_json_str(&out, content_msg.ptr, content_msg.len);
    sb_push_cstr(&out, ",\"details\":{\"path\":");
    sb_push_json_str(&out, written.ptr, written.len);
    sb_push_cstr(&out, ",\"turns\":");
    sb_push_u32(&out, (uint32_t)session->turn_count);
    sb_push_cstr(&out, "}}");
    return write_ok_str(out.ptr, out.len);
}

/* ---------------- Exported `vanora-plugin` World Entrypoints ---------------- */

__attribute__((export_name("activate")))
int32_t export_activate(const char *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    return write_ok_cstr(REGISTRATION_JSON);
}

__attribute__((export_name("on-config-change")))
int32_t export_on_config_change(const char *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    mem_zero(ret_area, 16);
    ret_area[0] = 0;
    return (int32_t)(size_t)ret_area;
}

__attribute__((export_name("shutdown")))
void export_shutdown(void) {
    mem_zero(sessions, sizeof(sessions));
}

__attribute__((export_name("execute-command")))
int32_t export_execute_command(
    const char *name_ptr,
    size_t name_len,
    const char *args_ptr,
    size_t args_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;

    if (!slice_eq(name_ptr, name_len, "grill-me")) {
        return write_err_cstr(ERR_UNSUPPORTED, "unknown command");
    }

    StrSlice trimmed = trim_slice(args_ptr, args_len);
    int needs_plan = (trimmed.len == 0);
    StrSlice plan_slice;
    if (needs_plan) {
        StrSlice fallback = { "(no plan supplied)", 18 };
        plan_slice = dup_slice(fallback);
    } else {
        plan_slice = dup_slice(trimmed);
    }

    SessionState *session = find_or_create_session(sid_ptr, sid_len);
    session->plan = plan_slice;
    session->turn_count = 0;

    log_info_str("grill-me started for session ", sid_ptr, sid_len);

    StrBuf prompt;
    sb_init(&prompt, 1024);
    sb_push_cstr(&prompt, "You are running /grill-me, a chat-driven design interview.\n\nPlan:\n");
    sb_push_n(&prompt, plan_slice.ptr, plan_slice.len);
    sb_push_cstr(
        &prompt,
        "\n\nProtocol:\n"
        "- Investigate codebase-answerable facts before asking. Do not ask the user to repeat facts the code establishes.\n"
        "- Ask exactly one question at a time in normal chat. Never use a form, dialog, or UI request.\n"
        "- After each user answer, call grill_record_turns with the explicit answer. Use resolved only when the user actually answered; otherwise use open or needs-codebase-check.\n"
        "- Do not invent answers and do not record the same answer twice.\n"
        "- Evaluate conflicts and remaining ambiguity before asking the next question.\n"
        "- When the interview is complete, or the user asks to stop, call grill_save_results with summary, agreedDecisions, openRisks, and nextDecisionNeeded.\n"
        "- Tell the user where the result was saved."
    );
    if (needs_plan) {
        sb_push_cstr(
            &prompt,
            "\n\nNo plan was supplied. Your first question must ask for a concrete plan; record the answer as the first turn with question \"What is the plan?\"."
        );
    }

    StrBuf out;
    sb_init(&out, prompt.len + 64);
    sb_push_cstr(&out, "{\"prompt\":");
    sb_push_json_str(&out, prompt.ptr, prompt.len);
    sb_push_char(&out, '}');
    return write_ok_str(out.ptr, out.len);
}

__attribute__((export_name("execute-tool")))
int32_t export_execute_tool(
    const char *name_ptr,
    size_t name_len,
    const char *input_ptr,
    size_t input_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;

    if (slice_eq(name_ptr, name_len, "grill_record_turns")) {
        return handle_record_turns(input_ptr, input_len, sid_ptr, sid_len);
    }
    if (slice_eq(name_ptr, name_len, "grill_save_results")) {
        return handle_save_results(input_ptr, input_len, sid_ptr, sid_len);
    }
    return write_err_cstr(ERR_UNSUPPORTED, "unknown tool");
}

__attribute__((export_name("on-hook")))
int32_t export_on_hook(
    const char *ev_ptr,
    size_t ev_len,
    const char *payload_ptr,
    size_t payload_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)payload_ptr;
    (void)payload_len;
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;

    if (slice_eq(ev_ptr, ev_len, "session_start") || slice_eq(ev_ptr, ev_len, "session-start")) {
        (void)find_or_create_session(sid_ptr, sid_len);
    } else if (slice_eq(ev_ptr, ev_len, "session_shutdown") ||
               slice_eq(ev_ptr, ev_len, "session-shutdown")) {
        delete_session(sid_ptr, sid_len);
    }
    return write_ok_cstr("{}");
}

__attribute__((export_name("on-context-build")))
int32_t export_on_context_build(
    const void *items_ptr,
    size_t items_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)items_ptr;
    (void)items_len;
    (void)sid_ptr;
    (void)sid_len;
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;

    mem_zero(ret_area, 40);
    return (int32_t)(size_t)ret_area;
}

__attribute__((export_name("handle-service")))
int32_t export_handle_service(
    const char *svc_ptr,
    size_t svc_len,
    const char *method_ptr,
    size_t method_len,
    const char *payload_ptr,
    size_t payload_len
) {
    (void)svc_ptr;
    (void)svc_len;
    (void)method_ptr;
    (void)method_len;
    (void)payload_ptr;
    (void)payload_len;
    return write_err_cstr(ERR_UNSUPPORTED, "unsupported service");
}

__attribute__((export_name("invoke-seam")))
int32_t export_invoke_seam(
    const char *seam_ptr,
    size_t seam_len,
    const char *op_ptr,
    size_t op_len,
    const char *payload_ptr,
    size_t payload_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)seam_ptr;
    (void)seam_len;
    (void)op_ptr;
    (void)op_len;
    (void)payload_ptr;
    (void)payload_len;
    (void)sid_ptr;
    (void)sid_len;
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;
    return write_err_cstr(ERR_UNSUPPORTED, "unsupported seam");
}

__attribute__((export_name("tui-init")))
int32_t export_tui_init(
    const char *panel_ptr,
    size_t panel_len,
    const char *args_ptr,
    size_t args_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)panel_ptr;
    (void)panel_len;
    (void)args_ptr;
    (void)args_len;
    (void)sid_ptr;
    (void)sid_len;
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;
    return write_err_cstr(ERR_UNSUPPORTED, "unknown TUI panel");
}

__attribute__((export_name("tui-update")))
int32_t export_tui_update(
    const char *panel_ptr,
    size_t panel_len,
    const char *ev_ptr,
    size_t ev_len,
    const char *st_ptr,
    size_t st_len,
    const char *sid_ptr,
    size_t sid_len,
    const char *cwd_ptr,
    size_t cwd_len,
    int32_t has_host,
    const char *host_ptr,
    size_t host_len,
    int32_t view_only
) {
    (void)panel_ptr;
    (void)panel_len;
    (void)ev_ptr;
    (void)ev_len;
    (void)st_ptr;
    (void)st_len;
    (void)sid_ptr;
    (void)sid_len;
    (void)cwd_ptr;
    (void)cwd_len;
    (void)has_host;
    (void)host_ptr;
    (void)host_len;
    (void)view_only;
    return write_err_cstr(ERR_UNSUPPORTED, "unknown TUI panel");
}
