// Code in place of sops's key source of this name, which the sealer doesn't link (ADR 36): it seals to age keys only,
// and the cloud SDKs behind the others would make the WebAssembly module tens of megabytes. The build swaps it in with
// `go build -overlay` (build.sh); the names are the ones the rest of sops uses.

package kms

import (
	"errors"
	"time"
)

const KeyTypeIdentifier = "kms"

var errUnlinked = errors.New("AWS KMS isn't linked into this build of sops")

type MasterKey struct {
	Arn               string
	Role              string
	EncryptedKey      string
	CreationDate      time.Time
	EncryptionContext map[string]*string
	AwsProfile        string
}

func NewMasterKey(arn string, role string, context map[string]*string) *MasterKey {
	return &MasterKey{Arn: arn, Role: role, EncryptionContext: context}
}

func NewMasterKeyWithProfile(arn string, role string, context map[string]*string, awsProfile string) *MasterKey {
	return &MasterKey{Arn: arn, Role: role, EncryptionContext: context, AwsProfile: awsProfile}
}

func NewMasterKeyFromArn(arn string, context map[string]*string, awsProfile string) *MasterKey {
	return &MasterKey{Arn: arn, EncryptionContext: context, AwsProfile: awsProfile}
}

func MasterKeysFromArnString(arn string, context map[string]*string, awsProfile string) []*MasterKey {
	return nil
}

func (key *MasterKey) Encrypt([]byte) error           { return errUnlinked }
func (key *MasterKey) EncryptIfNeeded([]byte) error   { return errUnlinked }
func (key *MasterKey) EncryptedDataKey() []byte       { return []byte(key.EncryptedKey) }
func (key *MasterKey) SetEncryptedDataKey(enc []byte) { key.EncryptedKey = string(enc) }
func (key *MasterKey) Decrypt() ([]byte, error)       { return nil, errUnlinked }
func (key *MasterKey) NeedsRotation() bool            { return false }
func (key *MasterKey) ToString() string               { return "" }
func (key *MasterKey) ToMap() map[string]interface{}  { return map[string]interface{}{} }
func (key *MasterKey) TypeToIdentifier() string       { return KeyTypeIdentifier }
