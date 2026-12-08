//go:build js && wasm

// The sops sealer's browser half (ADR 36): sops's own packages compiled to WebAssembly, behind `sloppodSops` on the
// page's global object. Each function takes its input as JSON and returns `{"ok": ...}` or `{"error": "..."}`.
package main

import (
	"encoding/json"
	"syscall/js"

	"github.com/bo0tzz/sloppod/ui/sealers/sops/seal"
)

type checkInput struct {
	Format   string    `json:"format"`
	Template string    `json:"template"`
	Rule     seal.Rule `json:"rule"`
}

type sealInput struct {
	seal.Request
	Values map[string]string `json:"values"`
}

type verifyInput struct {
	checkInput
	Sealed string `json:"sealed"`
}

func answer(result interface{}, err error) interface{} {
	var out []byte
	if err != nil {
		out, _ = json.Marshal(map[string]string{"error": err.Error()})
	} else {
		out, _ = json.Marshal(map[string]interface{}{"ok": result})
	}
	return string(out)
}

func handler[T any](run func(T) (interface{}, error)) js.Func {
	return js.FuncOf(func(_ js.Value, args []js.Value) interface{} {
		var input T
		if len(args) != 1 || args[0].Type() != js.TypeString {
			return answer(nil, errString("give one JSON string"))
		}
		if err := json.Unmarshal([]byte(args[0].String()), &input); err != nil {
			return answer(nil, err)
		}
		return answer(run(input))
	})
}

type errString string

func (e errString) Error() string { return string(e) }

func main() {
	js.Global().Set("sloppodSops", js.ValueOf(map[string]interface{}{
		"check": handler(func(in checkInput) (interface{}, error) {
			return seal.Check(in.Format, in.Template, in.Rule)
		}),
		"seal": handler(func(in sealInput) (interface{}, error) {
			return seal.Seal(in.Request, in.Values)
		}),
		"verify": handler(func(in verifyInput) (interface{}, error) {
			return true, seal.Verify(in.Format, in.Sealed, in.Template, in.Rule)
		}),
	}))
	select {}
}
