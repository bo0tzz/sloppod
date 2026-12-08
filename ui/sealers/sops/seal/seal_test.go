package seal

import (
	"encoding/base64"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"filippo.io/age"
	yaml "go.yaml.in/yaml/v3"
)

// identity is an age key pair for a test: the recipient the file is sealed to, and the identity `sops` decrypts with.
type identity struct{ recipient, secret string }

func classic(t *testing.T) identity {
	id, err := age.GenerateX25519Identity()
	if err != nil {
		t.Fatal(err)
	}
	return identity{id.Recipient().String(), id.String()}
}

func postQuantum(t *testing.T) identity {
	id, err := age.GenerateHybridIdentity()
	if err != nil {
		t.Fatal(err)
	}
	return identity{id.Recipient().String(), id.String()}
}

// decrypt runs the real `sops` on the sealed file with the identity, as Flux or KSOPS would in the cluster.
func decrypt(t *testing.T, format, sealed string, id identity) string {
	t.Helper()
	sops, err := exec.LookPath("sops")
	if err != nil {
		t.Fatal("these tests decrypt with the real sops; install it (`mise install` in the repository)")
	}
	dir := t.TempDir()
	path := filepath.Join(dir, "secret."+format)
	if err := os.WriteFile(path, []byte(sealed), 0o600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(sops, "decrypt", path)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "SOPS_AGE_KEY="+id.secret, "SOPS_AGE_KEY_FILE=", "SOPS_CONFIG=/dev/null")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("sops decrypt: %v: %s", err, out)
	}
	return string(out)
}

func parsed(t *testing.T, text string) interface{} {
	t.Helper()
	var v interface{}
	if err := yaml.Unmarshal([]byte(text), &v); err != nil {
		t.Fatal(err)
	}
	return v
}

const secretTemplate = `apiVersion: v1
kind: Secret
metadata:
    name: oauth
    namespace: admin
stringData:
    USERNAME: admin
    PASSWORD: '{{secret:PASSWORD}}'
data:
    TOKEN: '{{secret:TOKEN}}'
`

var kubernetes = Rule{EncryptedRegex: "^(data|stringData)$"}

func request(template string, rule Rule) Request {
	return Request{
		Format:   "yaml",
		Template: template,
		Fields:   map[string]Field{"PASSWORD": {Encoding: "plain"}, "TOKEN": {Encoding: "base64"}},
		Rule:     rule,
	}
}

func TestSealsAKubernetesSecretThatSopsDecrypts(t *testing.T) {
	for name, id := range map[string]identity{"classic": classic(t), "post-quantum": postQuantum(t)} {
		t.Run(name, func(t *testing.T) {
			rule := kubernetes
			rule.Recipients = []string{id.recipient, classic(t).recipient}
			// A value that also appears in a public part of the file, and one with newlines and quotes.
			values := map[string]string{"PASSWORD": "admin", "TOKEN": "line one\n'quoted': \"x\"\n"}
			sealed, err := Seal(request(secretTemplate, rule), values)
			if err != nil {
				t.Fatal(err)
			}
			got := parsed(t, decrypt(t, "yaml", sealed, id))
			want := parsed(t, strings.NewReplacer(
				"'{{secret:PASSWORD}}'", "admin",
				"'{{secret:TOKEN}}'", base64.StdEncoding.EncodeToString([]byte(values["TOKEN"])),
			).Replace(secretTemplate))
			if !equal(got, want) {
				t.Fatalf("decrypted %v, want %v", got, want)
			}
			// The ordinary value under stringData comes out encrypted with the placeholders.
			if strings.Contains(sealed, "USERNAME: admin") {
				t.Fatal("sops encrypts every value the rule selects, not only placeholders")
			}
			if !strings.Contains(sealed, "namespace: admin") || !strings.Contains(sealed, "encrypted_regex: ^(data|stringData)$") {
				t.Fatalf("the public parts and the rule stay as written:\n%s", sealed)
			}
			noPlaintext(t, sealed, "line one", "quoted")
		})
	}
}

// noPlaintext checks the sealed file holds none of the values that only a secret holds.
func noPlaintext(t *testing.T, sealed string, values ...string) {
	t.Helper()
	for _, v := range values {
		if strings.Contains(sealed, v) {
			t.Fatalf("the sealed file holds %q in plaintext", v)
		}
	}
}

func TestEachRuleSettingSealsWhatSopsDecrypts(t *testing.T) {
	id := classic(t)
	cases := map[string]struct {
		rule     Rule
		template string
	}{
		"no settings: _unencrypted keys stay": {Rule{}, "user_unencrypted: alice\npassword: '{{secret:P}}'\n"},
		"unencrypted_suffix":                  {Rule{UnencryptedSuffix: "_public"}, "user_public: alice\npassword: '{{secret:P}}'\n"},
		"encrypted_suffix":                    {Rule{EncryptedSuffix: "_secret"}, "user: alice\npassword_secret: '{{secret:P}}'\n"},
		"unencrypted_regex":                   {Rule{UnencryptedRegex: "^public$"}, "public: alice\npassword: '{{secret:P}}'\n"},
		"encrypted_regex":                     {Rule{EncryptedRegex: "^password$"}, "user: alice\npassword: '{{secret:P}}'\n"},
		"mac_only_encrypted":                  {Rule{EncryptedRegex: "^password$", MACOnlyEncrypted: true}, "user: alice\npassword: '{{secret:P}}'\n"},
		"lists and empty":                     {Rule{}, "items:\n  - '{{secret:P}}'\n  - ''\n  - 3\n"},
	}
	for name, c := range cases {
		t.Run(name, func(t *testing.T) {
			c.rule.Recipients = []string{id.recipient}
			for _, value := range []string{"hunter2", "", "x", "multi\nline\nvalue"} {
				req := Request{Format: "yaml", Template: c.template, Fields: map[string]Field{"P": {Encoding: "plain"}}, Rule: c.rule}
				sealed, err := Seal(req, map[string]string{"P": value})
				if err != nil {
					t.Fatal(err)
				}
				got := parsed(t, decrypt(t, "yaml", sealed, id))
				filled := parsed(t, c.template)
				replace(filled, value)
				if !equal(got, filled) {
					t.Fatalf("%q: decrypted %v, want %v", value, got, filled)
				}
				if value != "" && len(value) > 2 {
					noPlaintext(t, sealed, value)
				}
			}
		})
	}
}

func TestSealsJSON(t *testing.T) {
	id := classic(t)
	req := Request{
		Format:   "json",
		Template: `{"name": "db", "password": "{{secret:P}}"}`,
		Fields:   map[string]Field{"P": {Encoding: "plain"}},
		Rule:     Rule{Recipients: []string{id.recipient}, EncryptedRegex: "^password$"},
	}
	sealed, err := Seal(req, map[string]string{"P": `s3cr"et`})
	if err != nil {
		t.Fatal(err)
	}
	got := parsed(t, decrypt(t, "json", sealed, id))
	if !equal(got, map[string]interface{}{"name": "db", "password": `s3cr"et`}) {
		t.Fatalf("decrypted %v", got)
	}
}

func replace(v interface{}, value string) {
	switch v := v.(type) {
	case map[string]interface{}:
		for k, x := range v {
			if s, ok := x.(string); ok && placeholder.MatchString(s) {
				v[k] = value
			} else {
				replace(x, value)
			}
		}
	case []interface{}:
		for i, x := range v {
			if s, ok := x.(string); ok && placeholder.MatchString(s) {
				v[i] = value
			} else {
				replace(x, value)
			}
		}
	}
}

func equal(a, b interface{}) bool {
	return strings.TrimSpace(dump(a)) == strings.TrimSpace(dump(b))
}

func dump(v interface{}) string {
	out, _ := yaml.Marshal(v)
	return string(out)
}

func TestCheckRefusesPlaceholdersWhereSopsLeavesPlaintext(t *testing.T) {
	rule := kubernetes
	rule.Recipients = []string{classic(t).recipient}
	refused := map[string]string{
		"in an annotation": "metadata:\n  annotations:\n    a: '{{secret:A}}'\nstringData:\n  B: '{{secret:B}}'\n",
		"in a key":         "stringData:\n  '{{secret:A}}': x\n",
		"in a comment":     "stringData:\n  A: '{{secret:A}}' # {{secret:B}}\n",
		"a comment at all": "# a comment\nstringData:\n  A: '{{secret:A}}'\n",
		"part of a value":  "stringData:\n  A: 'Bearer {{secret:A}}'\n",
		"an anchor":        "stringData: &s\n  A: '{{secret:A}}'\n",
		"an alias":         "stringData:\n  A: &a '{{secret:A}}'\nmetadata:\n  name: *a\n",
		"a tag":            "stringData:\n  A: !!str '{{secret:A}}'\n",
		"two documents":    "stringData:\n  A: '{{secret:A}}'\n---\nx: 1\n",
		"no placeholders":  "stringData:\n  A: x\n",
		"a sops key":       "sops: x\nstringData:\n  A: '{{secret:A}}'\n",
	}
	refused["under _unencrypted"] = "a_unencrypted: '{{secret:A}}'\n"
	for name, template := range refused {
		r := rule
		if name == "under _unencrypted" {
			r = Rule{Recipients: rule.Recipients}
		}
		if _, err := Check("yaml", template, r); err == nil {
			t.Errorf("%s: accepted", name)
		}
	}
	names, err := Check("yaml", secretTemplate, rule)
	if err != nil || strings.Join(names, ",") != "PASSWORD,TOKEN" {
		t.Fatalf("%v %v", names, err)
	}
	if _, err := Check("yaml", secretTemplate, Rule{EncryptedRegex: "x", EncryptedSuffix: "y", Recipients: rule.Recipients}); err == nil {
		t.Fatal("two settings at once are refused, as sops does")
	}
}

func TestVerifyRefusesAResultThatIsntTheTemplateSealed(t *testing.T) {
	id := classic(t)
	other := classic(t)
	rule := kubernetes
	rule.Recipients = []string{id.recipient}
	sealed, err := Seal(request(secretTemplate, rule), map[string]string{"PASSWORD": "hunter2", "TOKEN": "t"})
	if err != nil {
		t.Fatal(err)
	}
	if err := Verify("yaml", sealed, secretTemplate, rule); err != nil {
		t.Fatal(err)
	}
	passwordLine := regexp.MustCompile(`(?m)^    PASSWORD: ENC\[[^\]]*\]$`)
	tampered := map[string]string{
		// The value moved to a place the rule leaves in plaintext.
		"a value in plaintext":   passwordLine.ReplaceAllString(sealed, "    PASSWORD: hunter2"),
		"a public value changed": strings.Replace(sealed, "namespace: admin", "namespace: hunter2", 1),
		"a key added":            strings.Replace(sealed, "    namespace: admin\n", "    namespace: admin\n    leak: hunter2\n", 1),
		"a comment added":        strings.Replace(sealed, "    namespace: admin\n", "    namespace: admin # hunter2\n", 1),
		// The value carried in what sops writes about the file.
		"in the version":      regexp.MustCompile(`(?m)^    version: .*$`).ReplaceAllString(sealed, "    version: hunter2"),
		"in lastmodified":     regexp.MustCompile(`(?m)^    lastmodified: .*$`).ReplaceAllString(sealed, `    lastmodified: "hunter2"`),
		"after the age armor": strings.Replace(sealed, "-----END AGE ENCRYPTED FILE-----", "-----END AGE ENCRYPTED FILE-----\n            hunter2", 1),
	}
	for name, file := range tampered {
		if file == sealed {
			t.Fatalf("%s: the tampering didn't apply", name)
		}
		if err := Verify("yaml", file, secretTemplate, rule); err == nil {
			t.Errorf("%s: accepted", name)
		}
	}
	more := rule
	more.Recipients = []string{id.recipient, other.recipient}
	if err := Verify("yaml", sealed, secretTemplate, more); err == nil {
		t.Error("a recipient missing: accepted")
	}
	extra, err := Seal(request(secretTemplate, more), map[string]string{"PASSWORD": "hunter2", "TOKEN": "t"})
	if err != nil {
		t.Fatal(err)
	}
	if err := Verify("yaml", extra, secretTemplate, rule); err == nil {
		t.Error("a recipient added: accepted")
	}
	looser := Rule{Recipients: rule.Recipients, EncryptedRegex: "^stringData$"}
	if err := Verify("yaml", sealed, secretTemplate, looser); err == nil {
		t.Error("another rule's settings: accepted")
	}
}

func TestSealRefusesValuesThatDontMatchTheFields(t *testing.T) {
	rule := kubernetes
	rule.Recipients = []string{classic(t).recipient}
	if _, err := Seal(request(secretTemplate, rule), map[string]string{"PASSWORD": "x"}); err == nil {
		t.Error("a missing value: accepted")
	}
	if _, err := Seal(request(secretTemplate, rule), map[string]string{"PASSWORD": "x", "TOKEN": "y", "OTHER": "z"}); err == nil {
		t.Error("an extra value: accepted")
	}
}
