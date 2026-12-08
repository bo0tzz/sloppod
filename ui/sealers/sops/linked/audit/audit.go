// Code in place of sops's key source of this name, which the sealer doesn't link (ADR 36): it seals to age keys only,
// and the cloud SDKs behind the others would make the WebAssembly module tens of megabytes. The build swaps it in with
// `go build -overlay` (build.sh); the names are the ones the rest of sops uses.
package audit

// SubmitEvent drops the event: sops's auditing writes to PostgreSQL, which a browser has no use for.
func SubmitEvent(event interface{}) {}

type DecryptEvent struct{ File string }

type EncryptEvent struct{ File string }

type RotateEvent struct{ File string }
