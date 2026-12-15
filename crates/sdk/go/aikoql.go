// Package aikoql is the Go SDK for the AikoQL knowledge database. It
// speaks MCP JSON-RPC over TCP or stdio to an aikoql server — the
// same first-class surface the Python SDK and standard MCP clients use:
//
//	ctx := context.Background()
//	db, err := aikoql.Dial(ctx, "127.0.0.1:9090", aikoql.WithToken("s3cret"))
//	if err != nil { ... }
//	defer db.Close()
//	if err := db.Initialize(ctx); err != nil { ... }
//	ko, err := db.Remember(ctx, aikoql.RememberParams{
//	    TypeName: "person", Properties: map[string]any{"name": "ada"},
//	})
//	rows, err := db.Aikoql(ctx, "MATCH person RETURN *", "")
//
// DialStdio spawns the server instead and speaks MCP over its
// stdin/stdout — the docker-container contract (`docker run -i --rm
// image serve /data/aikoql`), token-free because stdio trusts the
// process boundary.
//
// A Client serializes its calls over one connection (the mutex is
// internal) — pool Clients like you would pool any DB connection, or open
// one per goroutine. Server push frames (notifications) are skipped and
// correlated by id, never by order.
//
// The wire transport is private to the Client: if a native protocol ever
// replaces MCP JSON-RPC, the tool surface above stays and only this file
// changes.
package aikoql

import (
	"bufio"
	"bytes"
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"
)

// MIN_SERVER_VERSION is the oldest aikoql server this SDK will talk
// to (the ND-12 version contract, mirrored from the Python SDK; pinned
// against the workspace version by the go-sdk CI job).
const MIN_SERVER_VERSION = "0.5.2"

// Version is the SDK's own version, advertised as the client identity by
// default. Distributors pin it at build time: -ldflags
// "-X github.com/anckursingh/aikoql/crates/sdk/go.Version=<version>". The default
// is the honest marker — a library cannot know its own module version at
// runtime (debug.ReadBuildInfo reports the MAIN module's).
var Version = "dev"

// McpError is a structured error from the MCP server (MRFC-0040 error
// codes): the tool-level ok/error envelope and RPC-level failures both
// carry it.
//
// Code is the AIKOQL application code (one of the Code* constants, or a newer server's code kept
// exactly as sent). RPCCode is the JSON-RPC error number when the server refused the request at
// the protocol level, and 0 when a tool ran and reported a failure. Branch on these, never on
// Message.
type McpError struct {
	Code       string `json:"code"`
	RPCCode    int    `json:"rpc_code,omitempty"`
	Message    string `json:"message"`
	Retryable  bool   `json:"retryable"`
	Suggestion string `json:"suggestion"`
	// Leader is the leader's client address on a NOT_LEADER refusal
	// (MRFC-0080 R4d), when the server knows it.
	Leader string `json:"leader,omitempty"`
	// Raw is the failed tool's answer text exactly as the server sent it (SDK-03): the text of the
	// result's first text block, "" when there is none, and "" for an error that is not a tool
	// failure.
	Raw string `json:"-"`
}

// The AIKOQL application codes. A server may send a code not listed here; it is kept as sent.
const (
	CodeUnknownTool     = "UNKNOWN_TOOL"
	CodeInvalidArgument = "INVALID_ARGUMENT"
	CodeAccessDenied    = "ACCESS_DENIED"
	CodeNotFound        = "NOT_FOUND"
	CodeValidationError = "VALIDATION_ERROR"
	CodeVersionConflict = "VERSION_CONFLICT"
	CodeRateLimited     = "RATE_LIMITED"
	CodeTimeout         = "TIMEOUT"
	CodeRetryable       = "RETRYABLE"
	CodeInternal        = "INTERNAL"
	CodeNotLeader       = "NOT_LEADER"
	CodeCompileError    = "COMPILE_ERROR"
	CodeVersionMismatch = "VERSION_MISMATCH"
	CodeUnavailable     = "UNAVAILABLE"
	// SDK-11: the protocol/errors.json taxonomy plus the SDK-local codes,
	// each exported as a constant matching its string exactly.
	CodeAuthenticationFailed = "AUTHENTICATION_FAILED"
	CodeAuthorizationFailed  = "AUTHORIZATION_FAILED"
	CodeInvalidQuery         = "INVALID_QUERY"
	CodeConflict             = "CONFLICT"
	CodeCancelled            = "CANCELLED"
	CodeResourceExhausted    = "RESOURCE_EXHAUSTED"
	CodeProtocolError        = "PROTOCOL_ERROR"
	CodeDataCorruption       = "DATA_CORRUPTION"
	CodeNotAProgram          = "NOT_A_PROGRAM"
	CodeFrameTooLarge        = "FRAME_TOO_LARGE"
	// A MATCH named a type the caller can see nowhere (AIKOQL-004); an empty answer is not this.
	CodeUnknownOntologyConcept = "UNKNOWN_ONTOLOGY_CONCEPT"
)

// The JSON-RPC 2.0 protocol codes, as found in McpError.RPCCode.
const (
	RPCParseError     = -32700
	RPCInvalidRequest = -32600
	RPCMethodNotFound = -32601
	RPCInvalidParams  = -32602
	RPCInternalError  = -32603
)

func (e *McpError) Error() string {
	return fmt.Sprintf("[%s] %s", e.Code, e.Message)
}

// clientConfig holds the dial options.
type clientConfig struct {
	token       string
	name        string
	version     string
	dialTimeout time.Duration
	tls         *tls.Config
}

// Option tunes Dial.
type Option func(*clientConfig)

// WithToken sends the --tcp-token credential in the initialize handshake
// (required by every TCP server since P3-M1).
func WithToken(token string) Option {
	return func(c *clientConfig) { c.token = token }
}

// WithTLS dials over TLS, for a server started with --tls-cert/--tls-key:
// the server's certificate is verified with cfg (nil RootCAs: the system
// roots) for the host in the address — ServerName is inferred from it when
// unset — before the token is ever sent. A NOT_LEADER re-dial uses it too.
func WithTLS(cfg *tls.Config) Option {
	return func(c *clientConfig) { c.tls = cfg }
}

// WithClientInfo sets the MCP client identity advertised at initialize.
func WithClientInfo(name, version string) Option {
	return func(c *clientConfig) { c.name, c.version = name, version }
}

// transport abstracts the frame stream: a TCP conn or a spawned server's
// stdio pipes. Two implementations — the SDK's one justified interface.
type transport interface {
	Write(p []byte) (int, error)
	Close() error
	SetDeadline(t time.Time) error
}

// Client is one MCP JSON-RPC connection to an aikoql server.
type Client struct {
	tr     transport
	r      *bufio.Reader
	mu     sync.Mutex // serializes frames: one in-flight call per conn
	nextID int64
	closed bool
	cfg    clientConfig
	// addr is the TCP address dialed ("" over stdio) — moved by a
	// NOT_LEADER leader hint.
	addr string
	// identity is the session identity the server last reported (SDK-07), under mu.
	identity *SessionIdentity
	// identityID is the request id identity came from (an initialize sent sets it and clears
	// identity); a reply from an earlier request is late and never replaces it. Under mu.
	identityID int64
	// qf is the SDK-06 tools/list probe cache (query.go).
	qf queryFeatures
}

// Dial opens a TCP connection to addr ("host:port"). The handshake is
// separate (Initialize) so a pooled Client can dial first and authenticate
// later; every aikoql TCP server requires the token.
func Dial(ctx context.Context, addr string, opts ...Option) (*Client, error) {
	cfg := clientConfig{name: "aikoql-go-sdk", version: Version, dialTimeout: 5 * time.Second}
	for _, o := range opts {
		o(&cfg)
	}
	conn, err := dialConn(ctx, addr, cfg)
	if err != nil {
		return nil, fmt.Errorf("aikoql: dial %s: %w", addr, err)
	}
	return &Client{tr: conn, r: bufio.NewReader(conn), cfg: cfg, addr: addr}, nil
}

// dialConn opens the TCP connection, with the TLS handshake when configured.
func dialConn(ctx context.Context, addr string, cfg clientConfig) (net.Conn, error) {
	d := net.Dialer{Timeout: cfg.dialTimeout}
	if cfg.tls == nil {
		return d.DialContext(ctx, "tcp", addr)
	}
	td := tls.Dialer{NetDialer: &d, Config: cfg.tls}
	return td.DialContext(ctx, "tcp", addr)
}

// DialStdio spawns bin with args and speaks MCP over its stdin/stdout.
// This is the docker-container contract — `docker run -i --rm image serve
// /data/aikoql` runs the same binary over the same stdio (the repo's
// e2e-volume-restart.js proves the container side). No token: stdio trusts
// the process boundary and the server's stdio mode needs no --tcp-token.
// The server's stderr is inherited so its logs stay visible. ctx bounds
// the spawn only — the process lives until Close, and per-call ctxs carry
// the call deadlines (a hung stdio server is killed at the deadline: a
// pipe has no socket deadline to set).
func DialStdio(ctx context.Context, bin string, args ...string) (*Client, error) {
	cfg := clientConfig{name: "aikoql-go-sdk", version: Version, dialTimeout: 5 * time.Second}
	cmd := exec.Command(bin, args...)
	cmd.Stderr = os.Stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, fmt.Errorf("aikoql: stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("aikoql: stdout pipe: %w", err)
	}
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("aikoql: start %s: %w", bin, err)
	}
	if err := ctx.Err(); err != nil {
		killErr := cmd.Process.Kill()
		waitErr := cmd.Wait()
		return nil, errors.Join(err, killErr, waitErr)
	}
	return &Client{tr: &stdioTransport{cmd: cmd, stdin: stdin}, r: bufio.NewReader(stdout), cfg: cfg}, nil
}

// stdioTransport adapts a spawned server's stdin/stdout to the transport
// contract. Deadlines become a kill timer: a hung stdio server cannot be
// given a socket deadline, and a killed child unblocks the read with an
// error.
type stdioTransport struct {
	cmd    *exec.Cmd
	stdin  io.WriteCloser
	cancel func() // stops the armed kill timer
}

func (s *stdioTransport) Write(p []byte) (int, error) {
	return s.stdin.Write(p)
}

func (s *stdioTransport) SetDeadline(t time.Time) error {
	if s.cancel != nil {
		s.cancel()
		s.cancel = nil
	}
	if t.IsZero() {
		return nil
	}
	d := time.Until(t)
	if d <= 0 {
		if err := s.cmd.Process.Kill(); err != nil {
			return fmt.Errorf("aikoql: kill %s: %w", s.cmd.Path, err)
		}
		return context.DeadlineExceeded
	}
	timer := time.AfterFunc(d, func() {
		if err := s.cmd.Process.Kill(); err != nil {
			fmt.Fprintf(os.Stderr, "aikoql: deadline kill %s: %v\n", s.cmd.Path, err)
		}
	})
	s.cancel = func() { timer.Stop() }
	return nil
}

// Close shuts the stdio server down gracefully: stdin EOF is the server's
// checkpoint-and-exit signal (main.rs stdio mode). A server that lingers
// past the grace window is killed.
func (s *stdioTransport) Close() error {
	cerr := s.stdin.Close()
	done := make(chan error, 1)
	go func() { done <- s.cmd.Wait() }()
	select {
	case waitErr := <-done:
		return errors.Join(cerr, waitErr)
	case <-time.After(2 * time.Second):
		killErr := s.cmd.Process.Kill()
		waitErr := <-done
		return errors.Join(cerr, killErr, waitErr)
	}
}

// Close closes the transport. Safe to call more than once.
func (c *Client) Close() error {
	c.mu.Lock()
	c.closed = true
	c.mu.Unlock()
	return c.tr.Close()
}

// rpcRequest is one JSON-RPC request frame.
type rpcRequest struct {
	JSONRPC string `json:"jsonrpc"`
	ID      int64  `json:"id"`
	Method  string `json:"method"`
	Params  any    `json:"params,omitempty"`
}

// rpcResponse covers both responses (id, result/error) and pushes (no id,
// method notifications/notify, params).
type rpcResponse struct {
	// RawMessage: a jsonrpc member f64 cannot read still answers its id, never noise to time out
	// (corpus corp-b10).
	JSONRPC json.RawMessage `json:"jsonrpc"`
	ID      int64           `json:"id,omitempty"`
	Method  string          `json:"method,omitempty"`
	Result  json.RawMessage `json:"result,omitempty"`
	Params  json.RawMessage `json:"params,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

// rpcError is a JSON-RPC error member. It decodes from any JSON value and never fails, so a
// matched response is never skipped as noise: a non-object error is INTERNAL, a non-string message
// is "", and data.code counts only as a non-empty string (the wire rule: docs/error-codes.md).
type rpcError struct {
	Code    json.RawMessage
	Message string
	AppCode string
}

func (e *rpcError) UnmarshalJSON(b []byte) error {
	var o map[string]json.RawMessage
	if json.Unmarshal(b, &o) != nil {
		return nil // not an object: no code, INTERNAL
	}
	e.Code = o["code"]
	_ = json.Unmarshal(o["message"], &e.Message) // justified: a non-string message reads as ""
	var data struct {
		Code json.RawMessage `json:"code"`
	}
	if json.Unmarshal(o["data"], &data) == nil {
		_ = json.Unmarshal(data.Code, &e.AppCode) // justified: a non-string data.code is no application code
	}
	return nil
}

func (e *rpcError) mcpError() *McpError {
	out := &McpError{Code: CodeInternal, Message: e.Message}
	if n, ok := protocolNumber(e.Code); ok {
		out.RPCCode = n
		out.Code = strconv.Itoa(n)
	}
	// a server that names the application code (data.code) is believed over the number
	if e.AppCode != "" {
		out.Code = e.AppCode
	}
	return out
}

// protocolNumber is a JSON-RPC error.code as the protocol number: only a JSON integer literal
// (no fraction, no exponent, not a string) within ±(2^53-1), the range every SDK reads exactly.
// Anything else is no number, and with no data.code the error is INTERNAL (FuzzErrorMapping).
func protocolNumber(raw json.RawMessage) (int, bool) {
	const maxSafe = 1<<53 - 1
	// Atoi parses into the platform's int: no narrowing conversion, and a value the int cannot
	// hold is no number on this platform (the range gate bounds the rest).
	n, err := strconv.Atoi(string(raw))
	if err != nil || n < -maxSafe || n > maxSafe {
		return 0, false
	}
	return n, true
}

// maxFrame is the §19 cap: an unterminated line past it is refused before
// the buffer can grow past the bound (ReadString would allocate the whole
// line first, transiently violating the memory bound).
const maxFrame = 1 << 20

// readLine reads one newline-terminated line under the §19 cap. ReadSlice
// reuses the bufio buffer; ErrBufferFull means the line does not fit, so
// bounded pieces accumulate until the cap trips.
func (c *Client) readLine() (string, error) {
	var buf []byte
	for {
		part, err := c.r.ReadSlice('\n')
		buf = append(buf, part...)
		if len(buf) > maxFrame {
			return "", &McpError{
				Code:       CodeFrameTooLarge,
				Message:    "response frame exceeds the 1 MiB cap",
				Suggestion: "The server sent an over-cap frame; reconnect.",
			}
		}
		if err != bufio.ErrBufferFull {
			return string(buf), err
		}
	}
}

// applyDeadline projects the context deadline onto the transport so a
// stalled server cannot hang the caller past ctx. The returned clear func
// disarms it when the call ends — on stdio the armed deadline is a kill
// timer and must not outlive the call it bounds.
func (c *Client) applyDeadline(ctx context.Context) (clear func() error, err error) {
	if err := ctx.Err(); err != nil {
		return nil, err // already cancelled — nothing is sent, the connection stays clean
	}
	if c.closed {
		// A call on a closed client fails observably (§7 principle 11: a
		// dead connection never deadlocks the caller) and a fresh Dial
		// recovers it. Checked before SetDeadline — the transport is gone
		// and would answer with a bare "use of closed network connection".
		return nil, &McpError{Code: "UNAVAILABLE",
			Message:    "the client is closed",
			Suggestion: "Connect again."}
	}
	var d time.Time
	stop := func() bool { return false }
	if dl, ok := ctx.Deadline(); ok {
		d = dl
	} else {
		// a cancellation-only context still interrupts a blocked read:
		// trip the deadline the moment the context is done
		stop = context.AfterFunc(ctx, func() {
			_ = c.tr.SetDeadline(time.Unix(1, 0))
		})
	}
	if err := c.tr.SetDeadline(d); err != nil {
		stop()
		return nil, fmt.Errorf("aikoql: set deadline: %w", err)
	}
	return func() error {
		stop()
		return c.tr.SetDeadline(time.Time{})
	}, nil
}

// The frozen §3.3 response-id correlation rules: a smaller id is skipped
// (id-less, notification, duplicate, or late — never an error), a larger id
// is a PROTOCOL_ERROR, equality matches.
const (
	corrSkip = iota
	corrMatch
	corrProtocol
)

// classifyID applies the frozen correlation rules to one response id.
// (FuzzRequestIDCorrelation.)
func classifyID(want, got int64) int {
	switch {
	case got < want:
		return corrSkip
	case got > want:
		return corrProtocol
	default:
		return corrMatch
	}
}

// request sends one JSON-RPC request and returns its result frame,
// skipping pushed notifications by id correlation.
func (c *Client) request(ctx context.Context, method string, params any) (json.RawMessage, error) {
	raw, _, err := c.requestID(ctx, method, params)
	return raw, err
}

// requestID is request, also returning the request's id: ids are assigned under mu in send order.
func (c *Client) requestID(ctx context.Context, method string, params any) (result json.RawMessage, id int64, err error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	clear, err := c.applyDeadline(ctx)
	if err != nil {
		return nil, id, err
	}
	defer func() {
		if cerr := clear(); cerr != nil {
			err = errors.Join(err, cerr)
		}
	}()
	c.nextID++
	id = c.nextID
	if method == "initialize" {
		// a handshake sent replaces the identity: until its reply there is none, and a reply to
		// any earlier request is late
		c.identity, c.identityID = nil, id
	}
	frame, err := json.Marshal(rpcRequest{JSONRPC: "2.0", ID: id, Method: method, Params: params})
	if err != nil {
		return nil, id, fmt.Errorf("aikoql: marshal %s: %w", method, err)
	}
	if _, err := c.tr.Write(append(frame, '\n')); err != nil {
		c.closed = true // the transport is gone — latch
		return nil, id, fmt.Errorf("aikoql: send %s: %w", method, err)
	}
	for {
		line, err := c.readLine()
		if err != nil {
			// The transport deadline can fire a hair before the ctx timer
			// marks DeadlineExceeded — either one is the frozen TIMEOUT.
			if errors.Is(ctx.Err(), context.DeadlineExceeded) ||
				errors.Is(err, os.ErrDeadlineExceeded) {
				return nil, id, &McpError{
					Code:      "TIMEOUT",
					Message:   fmt.Sprintf("no response for request %d within the deadline", id),
					Retryable: true,
					Suggestion: "Retry with backoff; the request may have " +
						"committed.",
				}
			}
			// The transport failed (EOF, close, over-cap frame): latch —
			// later calls fail fast with UNAVAILABLE instead of writing
			// into a dead socket. TIMEOUT above does NOT latch.
			c.closed = true
			var me *McpError
			if errors.As(err, &me) {
				return nil, id, err // keep the code (FRAME_TOO_LARGE)
			}
			return nil, id, fmt.Errorf("aikoql: read %s: %w", method, err)
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(line), &resp); err != nil {
			continue // tolerate non-JSON noise frames
		}
		switch classifyID(id, resp.ID) {
		case corrSkip:
			continue
		case corrProtocol:
			return nil, id, &McpError{
				Code:       CodeProtocolError,
				Message:    fmt.Sprintf("response id %d does not match request %d", resp.ID, id),
				Suggestion: "Check SDK/server version pairing.",
			}
		}
		if resp.Error != nil {
			return nil, id, resp.Error.mcpError()
		}
		return resp.Result, id, nil
	}
}

// stream sends one request and yields every data chunk of the response —
// the initial result frame is consumed for its stream id, then each
// notifications/notify frame carrying that id is handed to yieldFn until
// its done flag. The mutex is held for the whole stream: do not share the
// Client across goroutines while streaming.
func (c *Client) stream(ctx context.Context, method string, params any, yieldFn func(chunk json.RawMessage) error) (err error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	clear, err := c.applyDeadline(ctx)
	if err != nil {
		return err
	}
	defer func() {
		if cerr := clear(); cerr != nil {
			err = errors.Join(err, cerr)
		}
	}()
	c.nextID++
	id := c.nextID
	frame, err := json.Marshal(rpcRequest{JSONRPC: "2.0", ID: id, Method: method, Params: params})
	if err != nil {
		return fmt.Errorf("aikoql: marshal %s: %w", method, err)
	}
	if _, err := c.tr.Write(append(frame, '\n')); err != nil {
		c.closed = true // the transport is gone — latch
		return fmt.Errorf("aikoql: send %s: %w", method, err)
	}
	var streamID string
	total, received := 0, 0
	for {
		line, err := c.readLine()
		if err != nil {
			if cerr := ctx.Err(); cerr != nil && !errors.Is(cerr, context.DeadlineExceeded) {
				return cerr // the caller cancelled — never a TIMEOUT
			}
			if errors.Is(ctx.Err(), context.DeadlineExceeded) ||
				errors.Is(err, os.ErrDeadlineExceeded) {
				return &McpError{
					Code:      "TIMEOUT",
					Message:   fmt.Sprintf("no response for request %d within the deadline", id),
					Retryable: true,
					Suggestion: "Retry with backoff; the request may have " +
						"committed.",
				}
			}
			c.closed = true
			var me *McpError
			if errors.As(err, &me) {
				return err
			}
			return fmt.Errorf("aikoql: read %s: %w", method, err)
		}
		var resp rpcResponse
		if err := json.Unmarshal([]byte(line), &resp); err != nil {
			if streamID != "" {
				// non-JSON while a stream is open is a protocol violation
				return &McpError{Code: CodeProtocolError,
					Message: fmt.Sprintf("aikoql: %s: non-JSON frame while streaming", method)}
			}
			continue // pre-response noise, as the request loop skips it
		}
		if streamID != "" && !isJSONObject([]byte(line)) {
			// a valid-JSON non-object (null, an array, a scalar) while a
			// stream is open is a protocol violation, never noise
			return &McpError{Code: CodeProtocolError,
				Message: fmt.Sprintf("aikoql: %s: non-object frame while streaming", method)}
		}
		if resp.ID == id {
			if resp.Error != nil {
				return resp.Error.mcpError()
			}
			head, herr := decodeStreamChunk(resp.Result)
			if herr != nil {
				return herr // a malformed head is PROTOCOL_ERROR, never skipped
			}
			if head.Chunk != 0 {
				return &McpError{Code: CodeProtocolError,
					Message: "aikoql: the stream's first chunk is not 0"}
			}
			streamID = head.StreamID
			if head.TotalChunks == nil {
				return &McpError{Code: CodeProtocolError,
					Message: "aikoql: the stream head has no total_chunks"}
			}
			total = *head.TotalChunks
			// The response frame IS the first chunk (it carries the data;
			// for total_chunks == 1 there is no notify at all) — the Python
			// SDK yields it too, and the conformance transcript must match.
			if err := yieldFn(resp.Result); err != nil {
				return fmt.Errorf("aikoql: %s consumer: %w", method, err)
			}
			received++
			if total <= 1 || received >= total {
				return nil // total_chunks 0/1: the head is the whole stream (no notify)
			}
			continue
		}
		if streamID == "" || resp.Method != "notifications/notify" {
			continue // push before the response, or an unrelated event
		}
		ch, cerr := decodeStreamChunk(resp.Params)
		if cerr != nil {
			return cerr // a malformed notify while streaming is never skipped
		}
		if ch.StreamID != streamID {
			continue // another stream's frame — not ours
		}
		if ch.Chunk != received {
			return &McpError{Code: CodeProtocolError,
				Message: "aikoql: stream chunk out of order"}
		}
		if err := yieldFn(resp.Params); err != nil {
			return fmt.Errorf("aikoql: %s consumer: %w", method, err)
		}
		received++
		if ch.Done || (total > 0 && received >= total) {
			return nil // Python's exit condition: received == total_chunks, or done
		}
	}
}

// decodeStreamNotify decodes one notifications/notify params frame:
// stream_id plus the done flag. (FuzzDecodeStreamChunk.)
func decodeStreamNotify(params json.RawMessage) (streamID string, done bool, err error) {
	var p struct {
		StreamID string `json:"stream_id"`
		Done     bool   `json:"done"`
	}
	if err := json.Unmarshal(params, &p); err != nil {
		return "", false, err
	}
	return p.StreamID, p.Done, nil
}

// Initialize performs the MCP handshake (protocol version, client info,
// token) and enforces the ND-12 version contract: a server older than
// MIN_SERVER_VERSION fails fast with VERSION_MISMATCH.
func (c *Client) Initialize(ctx context.Context) error {
	params := map[string]any{
		"protocolVersion": "2024-11-05",
		"capabilities":    map[string]any{},
		"clientInfo":      map[string]any{"name": c.cfg.name, "version": c.cfg.version},
	}
	if c.cfg.token != "" {
		params["token"] = c.cfg.token
	}
	// a handshake replaces the identity: until it succeeds there is none (a failed one leaves none)
	c.mu.Lock()
	c.identity = nil
	c.mu.Unlock()
	raw, id, err := c.requestID(ctx, "initialize", params)
	if err != nil {
		return fmt.Errorf("aikoql: initialize: %w", err)
	}
	var res struct {
		ServerInfo struct {
			Version string `json:"version"`
		} `json:"serverInfo"`
	}
	if err := json.Unmarshal(raw, &res); err != nil {
		return fmt.Errorf("aikoql: initialize response: %w", err)
	}
	if versionLess(parseVersion(res.ServerInfo.Version), parseVersion(MIN_SERVER_VERSION)) {
		return &McpError{
			Code:       "VERSION_MISMATCH",
			Message:    fmt.Sprintf("server version %q is older than the SDK minimum %s", res.ServerInfo.Version, MIN_SERVER_VERSION),
			Suggestion: "Upgrade the aikoql server to a supported version",
		}
	}
	c.rememberIdentity(raw, id)
	return nil
}

// SessionIdentity is the identity the server says a session runs as (SDK-07). Source is "token"
// when the server assigned it from --tcp-token (TCP; a client cannot change it) and "client" when
// it is the stdio caller's own. Tenant and RunID are "" when unset.
type SessionIdentity struct {
	AgentID string   `json:"agent_id"`
	RunID   string   `json:"run_id"`
	Tenant  string   `json:"tenant"`
	Roles   []string `json:"roles"`
	Source  string   `json:"identity_source"`
}

// decodeSessionIdentity reads the identity an initialize result (_meta.session) or a session/init
// result (session) reports; nil when it reports none. Each member is read on its own: a member of
// the wrong type reads as unset, roles keeps the string members of an array, and an empty tenant
// or run_id is unset (the server refuses an empty tenant). (corpus surface identity)
func decodeSessionIdentity(result json.RawMessage) *SessionIdentity {
	var r struct {
		Session json.RawMessage `json:"session"`
		Meta    json.RawMessage `json:"_meta"`
	}
	if json.Unmarshal(result, &r) != nil {
		return nil
	}
	var s map[string]json.RawMessage
	if json.Unmarshal(r.Session, &s) != nil || s == nil {
		var meta struct {
			Session json.RawMessage `json:"session"`
		}
		if json.Unmarshal(r.Meta, &meta) != nil || json.Unmarshal(meta.Session, &s) != nil || s == nil {
			return nil
		}
	}
	str := func(raw json.RawMessage) (v string, ok bool) {
		return v, len(raw) > 0 && raw[0] == '"' && json.Unmarshal(raw, &v) == nil
	}
	field := func(k string) string {
		v, _ := str(s[k])
		return v
	}
	var items []json.RawMessage
	_ = json.Unmarshal(s["roles"], &items) // justified: roles that are not an array are none
	roles := []string{}
	for _, item := range items {
		if v, ok := str(item); ok {
			roles = append(roles, v)
		}
	}
	return &SessionIdentity{AgentID: field("agent_id"), RunID: field("run_id"), Tenant: field("tenant"),
		Roles: roles, Source: field("identity_source")}
}

// Identity is the session identity the server last reported (Initialize, SessionInit), or nil
// before the handshake, after a failed Initialize, or from a server that does not report one. A
// refused SessionInit leaves it unchanged. After a NOT_LEADER redirect it is the leader's report.
// It makes no request, and the result is a copy the caller may change.
func (c *Client) Identity() *SessionIdentity {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.identity == nil {
		return nil
	}
	id := *c.identity
	id.Roles = append([]string(nil), id.Roles...)
	return &id
}

// rememberIdentity keeps the identity a successful handshake result reports (a result reporting
// none leaves none), unless the reply is late: its request (id) was sent before the one the
// current identity came from, or before the latest initialize.
func (c *Client) rememberIdentity(result json.RawMessage, id int64) {
	ident := decodeSessionIdentity(result)
	c.mu.Lock()
	defer c.mu.Unlock()
	if id >= c.identityID {
		c.identity, c.identityID = ident, id
	}
}

// SessionParams establishes session identity (MRFC-0040). On TCP the
// identity is server-assigned by --tcp-token, so AgentID must be omitted
// there — only RunID is per-session.
type SessionParams struct {
	AgentID string   `json:"agent_id,omitempty"`
	RunID   string   `json:"run_id,omitempty"`
	Tenant  string   `json:"tenant,omitempty"`
	Roles   []string `json:"roles,omitempty"`
}

// SessionInit establishes session identity; subsequent calls inherit it.
func (c *Client) SessionInit(ctx context.Context, p SessionParams) error {
	raw, id, err := c.requestID(ctx, "session/init", p)
	if err != nil {
		return fmt.Errorf("aikoql: session/init: %w", err)
	}
	c.rememberIdentity(raw, id)
	return nil
}

// CallTool calls any registered MCP tool by name and returns its data
// payload — the escape hatch for tools without a typed wrapper here.
//
// MRFC-0080 R5b: a TCP client refused with NOT_LEADER and a leader hint
// reconnects to that leader, re-runs Initialize and retries the call
// once; the Client then stays on the leader. Session identity set with
// SessionInit is not replayed.
func (c *Client) CallTool(ctx context.Context, name string, arguments any) (json.RawMessage, error) {
	raw, err := c.callTool(ctx, name, arguments)
	var me *McpError
	if errors.As(err, &me) && me.Code == CodeNotLeader && me.Leader != "" && c.addr != "" {
		c.qf.mu.Lock()
		c.qf.checked = false // the new leader may list a different aikoql schema
		c.qf.schema = nil
		c.qf.mu.Unlock()
		if ferr := c.follow(ctx, me.Leader); ferr != nil {
			return nil, errors.Join(err, ferr)
		}
		return c.callTool(ctx, name, arguments)
	}
	return raw, err
}

// follow replaces the connection with one to the leader at addr and
// re-runs the handshake.
func (c *Client) follow(ctx context.Context, addr string) error {
	conn, err := dialConn(ctx, addr, c.cfg)
	if err != nil {
		return fmt.Errorf("aikoql: follow the leader hint %s: %w", addr, err)
	}
	c.mu.Lock()
	old := c.tr
	c.tr, c.r, c.addr = conn, bufio.NewReader(conn), addr
	c.mu.Unlock()
	_ = old.Close()
	return c.Initialize(ctx)
}

func (c *Client) callTool(ctx context.Context, name string, arguments any) (json.RawMessage, error) {
	params := map[string]any{"name": name}
	if arguments != nil {
		params["arguments"] = arguments
	}
	raw, err := c.request(ctx, "tools/call", params)
	if err != nil {
		return nil, fmt.Errorf("aikoql: %s: %w", name, err)
	}
	return decodeToolEnvelope(name, raw)
}

// decodeToolEnvelope decodes the MCP tools/call result (the name is only used in error text).
// The frame's isError decides failure, never the payload's own field names (SDK-03): true fails;
// false, absent or null succeeds; any other value is malformed. The text is the first content
// element that is an object with a string text member (other blocks are skipped; "" when there is
// none); structuredContent is not read. A success is that text whole; a failure is the server's
// {ok:false, error:{...}} envelope as an *McpError (each field read on its own), or INTERNAL when
// the text is not that envelope, Raw keeping the text exactly either way.
// (FuzzDecodeToolEnvelope, corpus surface tool_envelope; docs/error-codes.md.)
func decodeToolEnvelope(name string, raw json.RawMessage) (json.RawMessage, error) {
	var result map[string]json.RawMessage
	if err := json.Unmarshal(raw, &result); err != nil || result == nil {
		return nil, fmt.Errorf("aikoql: %s answered a result that is not an object", name)
	}
	var content []json.RawMessage
	_ = json.Unmarshal(result["content"], &content) // justified: content that is not an array holds no text
	text := ""
	for _, block := range content {
		var b struct {
			Text *string `json:"text"`
		}
		if json.Unmarshal(block, &b) == nil && b.Text != nil {
			text = *b.Text
			break
		}
	}
	switch isError := result["isError"]; string(isError) {
	case "", "null", "false":
	case "true":
		return nil, fmt.Errorf("aikoql: %s: %w", name, toolFailure(name, text))
	default:
		return nil, fmt.Errorf("aikoql: %s answered isError %s, not a boolean", name, isError)
	}
	if !json.Valid([]byte(text)) {
		return nil, fmt.Errorf("aikoql: %s payload is not JSON", name)
	}
	if err := f64Numbers(text); err != nil {
		return nil, fmt.Errorf("aikoql: %s payload %w", name, err)
	}
	return json.RawMessage(text), nil
}

// f64Numbers refuses a payload holding a number outside f64's range: every SDK refuses it, so
// none hands a caller a value the others could not read (corpus corp-b03/b04).
func f64Numbers(text string) error {
	dec := json.NewDecoder(strings.NewReader(text))
	dec.UseNumber()
	for {
		tok, err := dec.Token()
		if err == io.EOF {
			return nil
		}
		if err != nil {
			return err
		}
		if n, ok := tok.(json.Number); ok {
			if _, err := strconv.ParseFloat(string(n), 64); errors.Is(err, strconv.ErrRange) {
				return fmt.Errorf("holds a number outside f64's range")
			}
		}
	}
}

// toolFailure is a failed tool's text as an *McpError: the {ok:false, error:{...}} envelope's
// fields, each read on its own (code only as a non-empty string, else INTERNAL), or INTERNAL when
// the text is not that envelope. Raw is the text exactly.
func toolFailure(name, text string) *McpError {
	e := &McpError{Code: CodeInternal, Message: fmt.Sprintf("tool %s failed without an error envelope", name), Raw: text}
	var env struct {
		OK    json.RawMessage `json:"ok"`
		Error json.RawMessage `json:"error"`
	}
	var o map[string]json.RawMessage
	if json.Unmarshal([]byte(text), &env) != nil || string(env.OK) != "false" ||
		json.Unmarshal(env.Error, &o) != nil || o == nil {
		return e
	}
	str := func(k string) string {
		var v string
		_ = json.Unmarshal(o[k], &v) // justified: a field that is not a string reads as ""
		return v
	}
	e.Code, e.Message, e.Suggestion, e.Leader = str("code"), str("message"), str("suggestion"), str("leader")
	e.Retryable = string(o["retryable"]) == "true"
	if e.Code == "" {
		e.Code = CodeInternal
	}
	return e
}

// parseVersion mirrors the Python SDK's dotted-int tuple: non-numeric
// segments become -1 (never >=).
func parseVersion(v string) []int {
	parts := []int{}
	for _, seg := range strings.Split(v, ".") {
		n, err := strconv.Atoi(seg)
		if err != nil {
			parts = append(parts, -1)
			continue
		}
		parts = append(parts, n)
	}
	return parts
}

// versionLess compares two dotted version tuples segment by segment.
func versionLess(a, b []int) bool {
	for i := 0; i < len(a) && i < len(b); i++ {
		if a[i] != b[i] {
			return a[i] < b[i]
		}
	}
	return len(a) < len(b)
}

// isJSONObject reports whether the first non-whitespace byte is '{' —
// a frame that does not start an object is noise before the response and
// a protocol violation while a stream is open.
func isJSONObject(b []byte) bool {
	return len(bytes.TrimLeft(b, " \t\r\n")) > 0 && bytes.TrimLeft(b, " \t\r\n")[0] == '{'
}
