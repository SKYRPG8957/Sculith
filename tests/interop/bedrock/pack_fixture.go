package main

import (
	"archive/zip"
	"bytes"
	"crypto/aes"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
)

// Verify only the test texture. Never print a content key or write a plaintext pack.
func checkEncryptedFixture(data []byte, id, key, expected string) error {
	archive, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return err
	}
	read := func(name string) ([]byte, error) {
		file, err := archive.Open(name)
		if err != nil {
			return nil, err
		}
		defer file.Close()
		return io.ReadAll(io.LimitReader(file, 1<<20))
	}
	index, err := read("contents.json")
	if err != nil {
		return err
	}
	if len(index) <= 256 || !bytes.Equal(index[:8], []byte{0, 0, 0, 0, 0xfc, 0xb9, 0xcf, 0x9b}) ||
		index[16] != 36 || string(index[17:53]) != id {
		return errors.New("unexpected contents header or offer UUID")
	}
	if err := openFixture(key, index[256:]); err != nil {
		return err
	}
	var contents struct {
		Version int
		Content []struct{ Path, Key string }
	}
	if err := json.Unmarshal(index[256:], &contents); err != nil || contents.Version != 1 {
		return errors.New("unexpected contents document")
	}
	manifest, texture := false, false
	for _, entry := range contents.Content {
		switch entry.Path {
		case "manifest.json":
			raw, err := read(entry.Path)
			if err != nil {
				return err
			}
			var info struct{ Header struct{ UUID string } }
			manifest = entry.Key == "" && json.Unmarshal(raw, &info) == nil && info.Header.UUID == id
		case "textures/blocks/grass_top.png":
			raw, err := read(entry.Path)
			if err != nil {
				return err
			}
			if bytes.HasPrefix(raw, []byte("\x89PNG")) || entry.Key == key {
				return errors.New("test texture is cleartext or shares the index key")
			}
			if err := openFixture(entry.Key, raw); err != nil {
				return err
			}
			texture = fmt.Sprintf("%x", sha256.Sum256(raw)) == expected
		}
	}
	if !texture || !manifest {
		return errors.New("texture digest or manifest mismatch")
	}
	fmt.Printf("PASS: encrypted Bedrock fixture id=%s sha256=%x\n", id, sha256.Sum256(data))
	return nil
}

func openFixture(key string, data []byte) error {
	if len(key) != 32 {
		return errors.New("missing or invalid fixture key")
	}
	block, err := aes.NewCipher([]byte(key))
	if err != nil {
		return err
	}
	// CFB8 advances the feedback register by one ciphertext byte.
	var feedback, stream [aes.BlockSize]byte
	copy(feedback[:], key)
	for i, v := range data {
		block.Encrypt(stream[:], feedback[:])
		copy(feedback[:], feedback[1:])
		feedback[len(feedback)-1] = v
		data[i] ^= stream[0]
	}
	return nil
}
