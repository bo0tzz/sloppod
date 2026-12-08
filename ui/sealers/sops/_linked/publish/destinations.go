// Code in place of sops's key source of this name, which the sealer doesn't link (ADR 36): it seals to age keys only,
// and the cloud SDKs behind the others would make the WebAssembly module tens of megabytes. The build swaps it in with
// `go build -overlay` (build.sh); the names are the ones the rest of sops uses.
package publish

type unlinked struct{}

func (unlinked) Upload([]byte, string) error {
	return &NotImplementedError{"publishing isn't linked into this build of sops"}
}
func (unlinked) UploadUnencrypted(map[string]interface{}, string) error {
	return &NotImplementedError{"publishing isn't linked into this build of sops"}
}
func (unlinked) Path(fileName string) string { return fileName }

func NewS3Destination(s3Bucket, s3Prefix string) Destination { return unlinked{} }

func NewGCSDestination(gcsBucket, gcsPrefix string) Destination { return unlinked{} }

func NewVaultDestination(vaultAddress, vaultPath, kvMountName string, kvVersion int) Destination {
	return unlinked{}
}
