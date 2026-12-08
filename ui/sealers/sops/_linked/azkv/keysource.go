// Code in place of sops's key source of this name, which the sealer doesn't link (ADR 36): it seals to age keys only,
// and the cloud SDKs behind the others would make the WebAssembly module tens of megabytes. The build swaps it in with
// `go build -overlay` (build.sh); the names are the ones the rest of sops uses.

package azkv

import (
	"errors"
	"time"
)

const KeyTypeIdentifier = "azure_kv"

var errUnlinked = errors.New("Azure Key Vault isn't linked into this build of sops")

type MasterKey struct {
	VaultURL     string
	Name         string
	Version      string
	EncryptedKey string
	CreationDate time.Time
}

func NewMasterKey(vaultURL string, keyName string, keyVersion string) *MasterKey {
	return &MasterKey{VaultURL: vaultURL, Name: keyName, Version: keyVersion}
}

func NewMasterKeyWithOptionalVersion(vaultURL string, keyName string, keyVersion string) (*MasterKey, error) {
	return nil, errUnlinked
}

func NewMasterKeyFromURL(url string) (*MasterKey, error) { return nil, errUnlinked }

func MasterKeysFromURLs(urls string) ([]*MasterKey, error) { return nil, errUnlinked }

func (key *MasterKey) Encrypt([]byte) error           { return errUnlinked }
func (key *MasterKey) EncryptIfNeeded([]byte) error   { return errUnlinked }
func (key *MasterKey) EncryptedDataKey() []byte       { return []byte(key.EncryptedKey) }
func (key *MasterKey) SetEncryptedDataKey(enc []byte) { key.EncryptedKey = string(enc) }
func (key *MasterKey) Decrypt() ([]byte, error)       { return nil, errUnlinked }
func (key *MasterKey) NeedsRotation() bool            { return false }
func (key *MasterKey) ToString() string               { return "" }
func (key *MasterKey) ToMap() map[string]interface{}  { return map[string]interface{}{} }
func (key *MasterKey) TypeToIdentifier() string       { return KeyTypeIdentifier }
