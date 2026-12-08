// Package seal fills a template's placeholders with secret values and encrypts it as `sops encrypt` would, with
// sops's own packages (ADR 36). It runs in the browser, compiled to WebAssembly, so the values never leave it in
// plaintext: Check refuses a template that would leave a placeholder where sops doesn't encrypt, Seal makes the file,
// and Verify checks a sealed file is the template with everything the rule selects encrypted, as the runtime does
// again when the file arrives.
package seal

import (
	"bytes"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"time"

	"github.com/getsops/sops/v3"
	"github.com/getsops/sops/v3/aes"
	"github.com/getsops/sops/v3/age"
	"github.com/getsops/sops/v3/config"
	"github.com/getsops/sops/v3/keys"
	"github.com/getsops/sops/v3/stores/json"
	sopsyaml "github.com/getsops/sops/v3/stores/yaml"
	"github.com/getsops/sops/v3/version"
	yaml "go.yaml.in/yaml/v3"
)

// Rule is the `.sops.yaml` creation rule the runtime matched to the file's path: its age recipients and the settings
// that choose what sops encrypts. The runtime reads it from the repository's default branch, never the session's
// checkout.
type Rule struct {
	Recipients        []string `json:"recipients"`
	UnencryptedSuffix string   `json:"unencrypted_suffix,omitempty"`
	EncryptedSuffix   string   `json:"encrypted_suffix,omitempty"`
	UnencryptedRegex  string   `json:"unencrypted_regex,omitempty"`
	EncryptedRegex    string   `json:"encrypted_regex,omitempty"`
	MACOnlyEncrypted  bool     `json:"mac_only_encrypted,omitempty"`
}

// Field is how a placeholder's value goes into the file.
type Field struct {
	// Encoding is `plain`, or `base64` for a value the file holds base64-encoded (a Kubernetes Secret's `data`).
	Encoding string `json:"encoding"`
}

// Request is what the form seals: the agent's template, its fields, and the rule.
type Request struct {
	Format   string           `json:"format"`
	Template string           `json:"template"`
	Fields   map[string]Field `json:"fields"`
	Rule     Rule             `json:"rule"`
}

var (
	placeholder = regexp.MustCompile(`^\{\{secret:([A-Za-z0-9_.-]{1,64})\}\}$`)
	encrypted   = regexp.MustCompile(`^ENC\[AES256_GCM,data:[A-Za-z0-9+/=]*,iv:[A-Za-z0-9+/=]+,tag:[A-Za-z0-9+/=]+,type:(str|int|float|bool|bytes|time)\]$`)
)

const marker = "{{secret:"

// settings is the rule's settings as sops's metadata: with none of them, sops leaves `_unencrypted` keys alone.
func (r Rule) metadata() sops.Metadata {
	m := sops.Metadata{
		UnencryptedSuffix: r.UnencryptedSuffix,
		EncryptedSuffix:   r.EncryptedSuffix,
		UnencryptedRegex:  r.UnencryptedRegex,
		EncryptedRegex:    r.EncryptedRegex,
		MACOnlyEncrypted:  r.MACOnlyEncrypted,
	}
	if m.UnencryptedSuffix == "" && m.EncryptedSuffix == "" && m.UnencryptedRegex == "" && m.EncryptedRegex == "" {
		m.UnencryptedSuffix = sops.DefaultUnencryptedSuffix
	}
	return m
}

func (r Rule) validate() error {
	if len(r.Recipients) == 0 {
		return errors.New("the rule names no age recipients")
	}
	set := 0
	for _, s := range []string{r.UnencryptedSuffix, r.EncryptedSuffix, r.UnencryptedRegex, r.EncryptedRegex} {
		if s != "" {
			set++
		}
	}
	if set > 1 {
		return errors.New("the rule sets more than one of the suffixes and regexes, which sops refuses")
	}
	for _, s := range []string{r.UnencryptedRegex, r.EncryptedRegex} {
		if s == "" {
			continue
		}
		if _, err := regexp.Compile(s); err != nil {
			return fmt.Errorf("the rule's regex %q doesn't compile: %w", s, err)
		}
	}
	return nil
}

func store(format string) (sops.Store, error) {
	switch format {
	case "yaml":
		return sopsyaml.NewStore(&config.YAMLStoreConfig{}), nil
	case "json":
		return json.NewStore(&config.JSONStoreConfig{}), nil
	}
	return nil, fmt.Errorf("format %q isn't one sops seals here: yaml or json", format)
}

// plainOnly refuses what would make the template harder to be sure of: more than one document, comments, anchors,
// aliases and tags. JSON has none of these.
func plainOnly(format, template string) error {
	if format != "yaml" {
		return nil
	}
	dec := yaml.NewDecoder(strings.NewReader(template))
	documents := 0
	for {
		var doc yaml.Node
		err := dec.Decode(&doc)
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return fmt.Errorf("the template isn't YAML: %w", err)
		}
		documents++
		if documents > 1 {
			return errors.New("the template has more than one document; seal one per file")
		}
		if err := plainNode(&doc); err != nil {
			return err
		}
	}
	if documents == 0 {
		return errors.New("the template is empty")
	}
	return nil
}

func plainNode(node *yaml.Node) error {
	if node.HeadComment != "" || node.LineComment != "" || node.FootComment != "" {
		return errors.New("the template has a comment; leave comments out, since sops may leave them in plaintext")
	}
	if node.Anchor != "" || node.Kind == yaml.AliasNode {
		return errors.New("the template has a YAML anchor or alias; write each value out")
	}
	if node.Style&yaml.TaggedStyle != 0 {
		return errors.New("the template has a YAML tag; leave tags out")
	}
	for _, child := range node.Content {
		if err := plainNode(child); err != nil {
			return err
		}
	}
	return nil
}

func load(format, template string) (sops.TreeBranch, sops.Store, error) {
	s, err := store(format)
	if err != nil {
		return nil, nil, err
	}
	if err := plainOnly(format, template); err != nil {
		return nil, nil, err
	}
	branches, err := s.LoadPlainFile([]byte(template))
	if err != nil {
		return nil, nil, fmt.Errorf("the template isn't %s: %w", format, err)
	}
	if len(branches) != 1 {
		return nil, nil, errors.New("the template has to be one document")
	}
	if s.HasSopsTopLevelKey(branches[0]) {
		return nil, nil, errors.New("the template has a top-level `sops` key, which is where sops keeps its own")
	}
	return branches[0], s, nil
}

// walk calls leaf for every value in the branch, with its path, and key for every key; it stops at the first error.
func walk(value interface{}, path []string, leaf func(path []string, v interface{}) error, key func(k interface{}) error) error {
	switch v := value.(type) {
	case sops.TreeBranch:
		for _, item := range v {
			if err := key(item.Key); err != nil {
				return err
			}
			name, _ := item.Key.(string)
			if err := walk(item.Value, append(append([]string{}, path...), name), leaf, key); err != nil {
				return err
			}
		}
	case []interface{}:
		for _, item := range v {
			if err := walk(item, path, leaf, key); err != nil {
				return err
			}
		}
	default:
		return leaf(path, value)
	}
	return nil
}

// recordingCipher stands in for AES when finding which values sops would encrypt: it marks each one it's given.
type recordingCipher struct{}

const selectedMark = "\x00selected"

func (recordingCipher) Encrypt(interface{}, []byte, string) (string, error) { return selectedMark, nil }
func (recordingCipher) Decrypt(string, []byte, string) (interface{}, error) {
	return nil, errors.New("not for decrypting")
}

// selection is, for each value of the template in walking order, whether sops encrypts it under the rule: sops's own
// walk decides, run with a cipher that only marks what it's given.
func selection(format, template string, rule Rule) ([]bool, error) {
	branch, _, err := load(format, template)
	if err != nil {
		return nil, err
	}
	tree := sops.Tree{Branches: sops.TreeBranches{branch}, Metadata: rule.metadata()}
	if _, err := tree.Encrypt(make([]byte, 32), recordingCipher{}); err != nil {
		return nil, err
	}
	var selected []bool
	err = walk(tree.Branches[0], nil, func(_ []string, v interface{}) error {
		selected = append(selected, v == selectedMark)
		return nil
	}, func(interface{}) error { return nil })
	return selected, err
}

// Check says whether every placeholder in the template sits where the rule makes sops encrypt it, and returns the
// placeholders' names, in order of first appearance. A placeholder is the whole of a string value; one in a key, or
// as part of a value, is refused.
func Check(format, template string, rule Rule) ([]string, error) {
	if err := rule.validate(); err != nil {
		return nil, err
	}
	branch, _, err := load(format, template)
	if err != nil {
		return nil, err
	}
	selected, err := selection(format, template, rule)
	if err != nil {
		return nil, err
	}
	var names []string
	seen := map[string]bool{}
	index := 0
	err = walk(branch, nil, func(path []string, v interface{}) error {
		at := index
		index++
		s, ok := v.(string)
		if !ok {
			return nil
		}
		m := placeholder.FindStringSubmatch(s)
		if m == nil {
			if strings.Contains(s, marker) {
				return fmt.Errorf("the value at %s has a placeholder that isn't the whole value", strings.Join(path, "."))
			}
			return nil
		}
		if !selected[at] {
			return fmt.Errorf("the placeholder {{secret:%s}} at %s is where the rule leaves values in plaintext", m[1], strings.Join(path, "."))
		}
		if !seen[m[1]] {
			seen[m[1]] = true
			names = append(names, m[1])
		}
		return nil
	}, func(k interface{}) error {
		if s, ok := k.(string); ok && strings.Contains(s, marker) {
			return errors.New("a key holds a placeholder; sops leaves keys in plaintext")
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	if len(names) == 0 {
		return nil, errors.New("the template has no placeholders")
	}
	return names, nil
}

func ageKeys(recipients []string) (sops.KeyGroup, error) {
	var group sops.KeyGroup
	for _, r := range recipients {
		key, err := age.MasterKeyFromRecipient(r)
		if err != nil {
			return nil, fmt.Errorf("age recipient %q: %w", r, err)
		}
		group = append(group, key)
	}
	return group, nil
}

// Seal fills the template's placeholders with the values, as strings in the parsed tree rather than in its text, and
// encrypts it to the rule's recipients as `sops encrypt` would. The result is verified before it's returned.
func Seal(req Request, values map[string]string) (string, error) {
	names, err := Check(req.Format, req.Template, req.Rule)
	if err != nil {
		return "", err
	}
	for _, name := range names {
		if _, ok := req.Fields[name]; !ok {
			return "", fmt.Errorf("the placeholder %s has no field", name)
		}
		if _, ok := values[name]; !ok {
			return "", fmt.Errorf("no value for %s", name)
		}
	}
	if len(values) != len(names) {
		return "", errors.New("a value was given for a field the template doesn't have")
	}
	branch, s, err := load(req.Format, req.Template)
	if err != nil {
		return "", err
	}
	filled, err := fill(branch, func(name string) string {
		if req.Fields[name].Encoding == "base64" {
			return base64.StdEncoding.EncodeToString([]byte(values[name]))
		}
		return values[name]
	})
	if err != nil {
		return "", err
	}
	group, err := ageKeys(req.Rule.Recipients)
	if err != nil {
		return "", err
	}
	metadata := req.Rule.metadata()
	metadata.KeyGroups = []sops.KeyGroup{group}
	metadata.Version = version.Version
	tree := sops.Tree{Branches: sops.TreeBranches{filled.(sops.TreeBranch)}, Metadata: metadata}
	dataKey, errs := tree.GenerateDataKey()
	if len(errs) > 0 {
		return "", fmt.Errorf("encrypting the data key: %v", errs)
	}
	// What `sops encrypt` does once it has the data key (common.EncryptTree).
	cipher := aes.NewCipher()
	mac, err := tree.Encrypt(dataKey, cipher)
	if err != nil {
		return "", err
	}
	tree.Metadata.LastModified = time.Now().UTC()
	tree.Metadata.MessageAuthenticationCode, err = cipher.Encrypt(mac, dataKey, tree.Metadata.LastModified.Format(time.RFC3339))
	if err != nil {
		return "", err
	}
	out, err := s.EmitEncryptedFile(tree)
	if err != nil {
		return "", err
	}
	if err := Verify(req.Format, string(out), req.Template, req.Rule); err != nil {
		return "", fmt.Errorf("the sealed file failed its own check, so it wasn't sent: %w", err)
	}
	return string(out), nil
}

func fill(value interface{}, valueOf func(string) string) (interface{}, error) {
	switch v := value.(type) {
	case sops.TreeBranch:
		for i := range v {
			filled, err := fill(v[i].Value, valueOf)
			if err != nil {
				return nil, err
			}
			v[i].Value = filled
		}
		return v, nil
	case []interface{}:
		for i := range v {
			filled, err := fill(v[i], valueOf)
			if err != nil {
				return nil, err
			}
			v[i] = filled
		}
		return v, nil
	case string:
		if m := placeholder.FindStringSubmatch(v); m != nil {
			return valueOf(m[1]), nil
		}
	}
	return value, nil
}

// The keys sops writes in its block for an age-only file, besides the rule's own settings.
var sopsBlock = map[string]bool{"age": true, "lastmodified": true, "mac": true, "version": true}

var (
	sopsVersion = regexp.MustCompile(`^[0-9]+\.[0-9]+\.[0-9]+$`)
	// An age-encrypted data key, all of it: the armor and base64 lines, nothing else.
	ageArmor = regexp.MustCompile(`^-----BEGIN AGE ENCRYPTED FILE-----\n(?:[A-Za-z0-9+/=]+\n)+-----END AGE ENCRYPTED FILE-----\n?$`)
)

// blockValue says whether a value in the sops block has the shape sops writes for its key, so nothing else can ride
// along there: a version number, a time, an encrypted MAC, and recipients each with an armored data key.
func blockValue(key string, value interface{}) bool {
	switch key {
	case "version":
		s, ok := value.(string)
		return ok && sopsVersion.MatchString(s)
	case "lastmodified":
		switch v := value.(type) {
		case time.Time:
			return true
		case string:
			_, err := time.Parse(time.RFC3339, v)
			return err == nil
		}
		return false
	case "mac":
		s, ok := value.(string)
		return ok && encrypted.MatchString(s)
	case "age":
		keys, ok := value.([]interface{})
		if !ok || len(keys) == 0 {
			return false
		}
		for _, k := range keys {
			entry, ok := k.(sops.TreeBranch)
			if !ok || len(entry) != 2 {
				return false
			}
			for _, item := range entry {
				s, ok := item.Value.(string)
				switch {
				case !ok:
					return false
				case item.Key == "recipient":
				case item.Key == "enc" && ageArmor.MatchString(s):
				default:
					return false
				}
			}
		}
		return true
	}
	return false
}

// Verify checks that the sealed file is the template with everything the rule selects encrypted: the same keys in
// the same places and no others but the `sops` block; every value the rule leaves alone the template's own; every
// value it selects ciphertext (or empty, which sops leaves as it is); and a `sops` block of exactly the rule's
// recipients and settings. The template holds no values, so a file that passes holds no plaintext value.
func Verify(format, sealed, template string, rule Rule) error {
	if err := rule.validate(); err != nil {
		return err
	}
	s, err := store(format)
	if err != nil {
		return err
	}
	tmpl, _, err := load(format, template)
	if err != nil {
		return err
	}
	selected, err := selection(format, template, rule)
	if err != nil {
		return err
	}
	if err := plainOnly(format, sealed); err != nil {
		return fmt.Errorf("the sealed file: %w", err)
	}
	branches, err := s.LoadPlainFile([]byte(sealed))
	if err != nil || len(branches) != 1 {
		return errors.New("the sealed file isn't one document")
	}
	var body sops.TreeBranch
	var block interface{}
	for _, item := range branches[0] {
		if item.Key == "sops" {
			block = item.Value
			continue
		}
		body = append(body, item)
	}
	if block == nil {
		return errors.New("the sealed file has no sops block")
	}
	if err := sameShape(tmpl, body); err != nil {
		return err
	}
	var tvals, svals []interface{}
	collect := func(into *[]interface{}) func([]string, interface{}) error {
		return func(_ []string, v interface{}) error { *into = append(*into, v); return nil }
	}
	noKeys := func(interface{}) error { return nil }
	_ = walk(tmpl, nil, collect(&tvals), noKeys)
	_ = walk(body, nil, collect(&svals), noKeys)
	if len(tvals) != len(svals) || len(tvals) != len(selected) {
		return errors.New("the sealed file doesn't have the template's values")
	}
	for i := range tvals {
		if selected[i] {
			sv, ok := svals[i].(string)
			if !ok || !(sv == "" || encrypted.MatchString(sv)) {
				return errors.New("a value the rule encrypts isn't encrypted in the sealed file")
			}
			continue
		}
		if !reflect.DeepEqual(tvals[i], svals[i]) {
			return errors.New("a value the rule leaves in plaintext isn't the template's")
		}
	}
	return checkBlock(s, sealed, block, rule)
}

// sameShape checks that the sealed body has the template's keys, in the same places, and lists of the same lengths.
func sameShape(tmpl, body interface{}) error {
	switch t := tmpl.(type) {
	case sops.TreeBranch:
		b, ok := body.(sops.TreeBranch)
		if !ok || len(b) != len(t) {
			return errors.New("the sealed file's keys aren't the template's")
		}
		for i := range t {
			if t[i].Key != b[i].Key {
				return errors.New("the sealed file's keys aren't the template's")
			}
			if err := sameShape(t[i].Value, b[i].Value); err != nil {
				return err
			}
		}
	case []interface{}:
		b, ok := body.([]interface{})
		if !ok || len(b) != len(t) {
			return errors.New("the sealed file's lists aren't the template's")
		}
		for i := range t {
			if err := sameShape(t[i], b[i]); err != nil {
				return err
			}
		}
	default:
		switch body.(type) {
		case sops.TreeBranch, []interface{}:
			return errors.New("the sealed file has a map or list where the template has a value")
		}
	}
	return nil
}

func checkBlock(s sops.Store, sealed string, block interface{}, rule Rule) error {
	b, ok := block.(sops.TreeBranch)
	if !ok {
		return errors.New("the sops block isn't a map")
	}
	settings := map[string]interface{}{}
	m := rule.metadata()
	for k, v := range map[string]string{
		"unencrypted_suffix": m.UnencryptedSuffix,
		"encrypted_suffix":   m.EncryptedSuffix,
		"unencrypted_regex":  m.UnencryptedRegex,
		"encrypted_regex":    m.EncryptedRegex,
	} {
		if v != "" {
			settings[k] = v
		}
	}
	if m.MACOnlyEncrypted {
		settings["mac_only_encrypted"] = true
	}
	found := map[string]bool{}
	for _, item := range b {
		key, _ := item.Key.(string)
		if want, ok := settings[key]; ok {
			if !reflect.DeepEqual(want, item.Value) {
				return fmt.Errorf("the sops block's %s isn't the rule's", key)
			}
			found[key] = true
			continue
		}
		if !sopsBlock[key] {
			return fmt.Errorf("the sops block has %q, which isn't the rule's", key)
		}
		if !blockValue(key, item.Value) {
			return fmt.Errorf("the sops block's %s isn't what sops writes there", key)
		}
	}
	if len(found) != len(settings) {
		return errors.New("the sops block is missing a setting of the rule")
	}
	tree, err := s.LoadEncryptedFile([]byte(sealed))
	if err != nil {
		return fmt.Errorf("sops can't read the sealed file: %w", err)
	}
	if len(tree.Metadata.KeyGroups) != 1 || tree.Metadata.ShamirThreshold > 1 {
		return errors.New("the sealed file has key groups the rule doesn't")
	}
	var got []string
	for _, key := range tree.Metadata.KeyGroups[0] {
		a, ok := key.(*age.MasterKey)
		if !ok || len(a.EncryptedKey) == 0 {
			return fmt.Errorf("the sealed file is encrypted to a %s key the rule doesn't name", keyType(key))
		}
		got = append(got, a.Recipient)
	}
	want := append([]string{}, rule.Recipients...)
	sort.Strings(got)
	sort.Strings(want)
	if !reflect.DeepEqual(got, want) {
		return errors.New("the sealed file's recipients aren't the rule's")
	}
	if !encrypted.MatchString(tree.Metadata.MessageAuthenticationCode) {
		return errors.New("the sealed file's MAC isn't encrypted")
	}
	if !bytes.Contains([]byte(sealed), []byte("lastmodified")) {
		return errors.New("the sealed file has no lastmodified")
	}
	return nil
}

func keyType(key keys.MasterKey) string { return key.TypeToIdentifier() }
