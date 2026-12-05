// Command containerd-answers records containerd's own answers for the
// documents in Pamir's cases of manifests and image configs.
//
// It reads the cases file named by its argument and writes it to standard
// output with each case's answer filled in. A manifest's answer is the
// blobs containerd's `images.Children` reads from it and the labels
// containerd's client writes for them. A config's answer is the diff ids
// containerd's `images.RootFS` reads from it. A refusal is an answer too.
package main

import (
	"bytes"
	"context"
	_ "crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"

	"github.com/containerd/containerd/v2/core/content"
	"github.com/containerd/containerd/v2/core/images"
	"github.com/opencontainers/go-digest"
	ocispec "github.com/opencontainers/image-spec/specs-go/v1"
)

// Case is one document and the answer containerd gives for it.
type Case struct {
	// Name says what the case shows.
	Name string `json:"name"`
	// MediaType is the media type the document came with. An empty one
	// marks an image's config.
	MediaType string `json:"mediaType,omitempty"`
	// Text, Hex, and File each give the document: as text, in hexadecimal
	// for bytes that are not UTF-8, or as a file beside the cases file.
	Text *string `json:"text,omitempty"`
	Hex  string  `json:"hex,omitempty"`
	File string  `json:"file,omitempty"`
	// Accept marks a document as tools write it. Pamir has to take it.
	Accept bool    `json:"accept,omitempty"`
	Answer *Answer `json:"answer,omitempty"`
}

// Answer is what containerd read from a document.
type Answer struct {
	Refused string            `json:"refused,omitempty"`
	Blobs   *[]Blob           `json:"blobs,omitempty"`
	Labels  map[string]string `json:"labels,omitempty"`
	// LabelsRefused says that containerd's client stopped with a panic
	// while it labelled the blobs.
	LabelsRefused string    `json:"labelsRefused,omitempty"`
	DiffIDs       *[]string `json:"diffIds,omitempty"`
}

// Blob is one blob a document names, as Pamir reads it.
type Blob struct {
	MediaType   string            `json:"mediaType"`
	Digest      string            `json:"digest"`
	Size        int64             `json:"size"`
	Platform    *Platform         `json:"platform,omitempty"`
	Annotations map[string]string `json:"annotations,omitempty"`
}

// Platform is a blob's platform, as Pamir reads it.
type Platform struct {
	OS           string   `json:"os"`
	Architecture string   `json:"architecture"`
	Variant      string   `json:"variant,omitempty"`
	OSFeatures   []string `json:"osFeatures,omitempty"`
}

// store holds one document, and records the labels written on it.
type store struct {
	document []byte
	labels   map[string]string
}

type readerAt struct{ *bytes.Reader }

func (readerAt) Close() error { return nil }

func (s *store) ReaderAt(context.Context, ocispec.Descriptor) (content.ReaderAt, error) {
	return readerAt{bytes.NewReader(s.document)}, nil
}

func (s *store) Info(context.Context, digest.Digest) (content.Info, error) {
	return content.Info{}, errors.New("not served")
}

func (s *store) Update(_ context.Context, info content.Info, _ ...string) (content.Info, error) {
	s.labels = info.Labels
	return info, nil
}

func (s *store) Walk(context.Context, content.WalkFunc, ...string) error {
	return errors.New("not served")
}

func (s *store) Delete(context.Context, digest.Digest) error {
	return errors.New("not served")
}

func document(directory string, c Case) ([]byte, error) {
	switch {
	case c.Text != nil:
		return []byte(*c.Text), nil
	case c.Hex != "":
		return hex.DecodeString(c.Hex)
	default:
		return os.ReadFile(filepath.Join(directory, c.File))
	}
}

// labels runs containerd's labelling of a document's children, and turns a
// panic into a refusal.
func labels(s *store, descriptor ocispec.Descriptor) (labels map[string]string, refused string) {
	defer func() {
		if recovered := recover(); recovered != nil {
			labels, refused = nil, fmt.Sprint(recovered)
		}
	}()
	handler := images.SetChildrenMappedLabels(s, images.ChildrenHandler(s), nil)
	if _, err := handler(context.Background(), descriptor); err != nil {
		return nil, err.Error()
	}
	return s.labels, ""
}

func answer(directory string, c Case) (*Answer, error) {
	text, err := document(directory, c)
	if err != nil {
		return nil, err
	}
	s := &store{document: text}
	descriptor := ocispec.Descriptor{
		MediaType: c.MediaType,
		Digest:    digest.FromBytes(text),
		Size:      int64(len(text)),
	}
	ctx := context.Background()
	if c.MediaType == "" {
		// images.RootFS decodes the config as an ocispec.Image. containerd's
		// transfer unpacker decodes its own unpackConfig instead
		// (core/unpack/unpacker.go), whose fields are a subset of Image's
		// fields, with the same tags. Pamir refuses repeated and case-variant keys,
		// so no config it takes reads otherwise in either struct.
		descriptor.MediaType = ocispec.MediaTypeImageConfig
		diffIDs, err := images.RootFS(ctx, s, descriptor)
		if err != nil {
			return &Answer{Refused: err.Error()}, nil
		}
		read := []string{}
		for _, diffID := range diffIDs {
			read = append(read, diffID.String())
		}
		return &Answer{DiffIDs: &read}, nil
	}
	if !images.IsManifestType(c.MediaType) && !images.IsIndexType(c.MediaType) {
		return nil, fmt.Errorf("case %q: %s is not a manifest's or an index's media type", c.Name, c.MediaType)
	}
	children, err := images.Children(ctx, s, descriptor)
	if err != nil {
		return &Answer{Refused: err.Error()}, nil
	}
	blobs := []Blob{}
	for _, child := range children {
		blob := Blob{
			MediaType:   child.MediaType,
			Digest:      child.Digest.String(),
			Size:        child.Size,
			Annotations: child.Annotations,
		}
		if child.Platform != nil {
			blob.Platform = &Platform{
				OS:           child.Platform.OS,
				Architecture: child.Platform.Architecture,
				Variant:      child.Platform.Variant,
				OSFeatures:   child.Platform.OSFeatures,
			}
		}
		blobs = append(blobs, blob)
	}
	read := &Answer{Blobs: &blobs}
	read.Labels, read.LabelsRefused = labels(s, descriptor)
	return read, nil
}

func run(path string, output io.Writer) error {
	text, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	var cases []Case
	if err := json.Unmarshal(text, &cases); err != nil {
		return err
	}
	for i := range cases {
		if cases[i].Answer, err = answer(filepath.Dir(path), cases[i]); err != nil {
			return err
		}
	}
	encoder := json.NewEncoder(output)
	encoder.SetEscapeHTML(false)
	encoder.SetIndent("", "  ")
	return encoder.Encode(cases)
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: containerd-answers <cases.json>")
		os.Exit(2)
	}
	if err := run(os.Args[1], os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
