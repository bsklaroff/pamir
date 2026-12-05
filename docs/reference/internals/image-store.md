# Image store

containerd's image store is Pamir's only image store. Pamir keeps no image records of its own: an
image record in a namespace's containerd namespace is that namespace's image, whoever wrote it.

Three kinds of program write to the store:

- `pamird` writes for Pamir's image API.
- Pamir's registry serves each namespace's registry straight from containerd's store, and keeps no
  storage of its own. A push lands in containerd, and a pull from the registry reads from
  containerd. A registry usually keeps its own storage, apart from any runtime's store.
- Any program on the host that holds containerd's socket can write to the store, such as BuildKit
  building into a namespace. An image it writes is an image like any pushed one: the image API
  lists it, a pod starts from it, and the registry serves it. Pamir cannot check such a write as it
  checks a push that comes through its own registry, so a build on the host can use the reserve's
  space or move a tag.

The `pamir-image-store` crate holds the rules `pamird` and the registry share for the store, so that
a record either one writes reads the same way to the other. The rules are in five modules:

- `namespace`: the containerd namespace that corresponds to a Pamir namespace
- `record`: the name of an image record
- `manifest`: reading a manifest, the labels that keep its blobs, and the keys of unpacked layers
- `lease`: the leases Pamir keeps
- `reserve`: the reserve of free space

`pamir-image-store` makes no containerd calls. Its caller reads from containerd through
`pamir-containerd`, passes what it read to a `pamir-image-store` function, and carries out the
answer. For example, `pamird` passes `pamir-containerd`'s listing of namespaces to
`pamir-image-store`'s `namespace::take_up` function, and makes the namespace if the answer is
`Make`.

## containerd namespaces

Each Pamir namespace has its own containerd namespace, named `pamir-` and the namespace's name, so
the namespace `web` is kept in `pamir-web`. Pamir marks a containerd namespace it made with the
label `pamir.dev/namespace`, set to the namespace's name.

`namespace::take_up` decides what to do with a namespace's containerd namespace, from containerd's
listing of namespaces:

| The listing | Decision |
|---|---|
| does not name the containerd namespace | `Make`: make it, with the label |
| names it, with the label and this namespace's name | `Take`: use it |
| names it, with no label | `Refuse` |
| names it, with the label and another name | `Refuse` |

So Pamir refuses a containerd namespace that another program made, such as one a builder created by
writing into it first. `take_up` decides from the listing because containerd's `get` of one
namespace answers success with no labels for a namespace that does not exist.

## Record names

containerd keys an image record by its name, and takes any name that is not empty. Pamir reads a
record's name in one of two forms, with the repository and the tag as the OCI distribution
specification defines them:

```text
<repository>:<tag>
<repository>@<digest>
```

A digest is SHA-256 or SHA-512. A repository holds no `:`, so a record whose name has neither
form, such as `localhost:5000/x:1`, belongs to no repository.

A tag never moves. Once a tag names a manifest, a push cannot point it at another, and removing the
tag is the only way to change it. The rule has three reasons:

- A build finds its parent image by tag, so a tag that moved could swap what is built on it.
- containerd's garbage collector removes a manifest that no image record names. A tag moved to a
  new manifest would leave the old one unnamed, and the collector could remove it while a caller
  still starts pods from its digest.
- A program that resolves a tag gets the same image each time, without having to use a digest.

`record::push_tag` decides what a push of a tag does:

| The tag's record | Decision |
|---|---|
| none | make the record |
| names the pushed manifest | write nothing, so a retried push succeeds |
| names another manifest | refuse the push |

A pod names an image by digest. `record::digest_filter` gives the filter that finds the records of
one manifest.

## Manifests

`manifest::read` is Pamir's one manifest reader. It reads every document as containerd 2.4.1 does,
and refuses a document containerd might read another way: one with a field twice, a field whose
name differs from a known one only by case, bytes that are not UTF-8, or nesting past 128 levels.
The caller passes the media type the document came with, cut at its first `;`, and the media type
decides the form:

| Media type | `Form` | Blobs |
|---|---|---|
| `application/vnd.oci.image.manifest.v1+json` | `Image` | the config, then the layers |
| `application/vnd.docker.distribution.manifest.v2+json` | `Image` | the config, then the layers |
| `application/vnd.oci.image.index.v1+json` | `Index` | the manifests |
| `application/vnd.docker.distribution.manifest.list.v2+json` | `Index` | the manifests |

`manifest::diff_ids` reads an image config's diff ids by the same rules.

`crates/pamir-image-store/tests/it/manifests/containerd.json` holds documents with the answers
containerd's own code gives for them, and the tests hold the reader to those answers. The test's
snapshot lists every document the reader refuses and containerd reads. `just containerd-answers`
checks the recorded answers against containerd's code.

### Labels and chain keys

containerd's garbage collector keeps a blob only while something refers to it. An image record
refers to its manifest. The collector does not read a manifest's JSON, so the manifest's blob in
the content store refers to its config and layers through labels: one label for each, whose value
is that blob's digest. An index's blob refers to its manifests the same way. With those labels, an
image record keeps the whole image.

`manifest::collector_labels` gives a manifest or an index these labels, as containerd's client
writes them when it pulls:

| Named blob | Label |
|---|---|
| a config | `containerd.io/gc.ref.content.config` |
| a layer | `containerd.io/gc.ref.content.l.<n>` |
| an image manifest | `containerd.io/gc.ref.content.m.<n>` |
| a referrer | `containerd.io/gc.ref.content.referrer.sha256.<first 12 hex digits>` |
| any other | `containerd.io/gc.ref.content.<n>` |

An unpacked layer's snapshot is named by its chain key. The first layer's key is its diff id, and
each later key is the SHA-256 of the key before it, a space, and the layer's diff id. containerd and
BuildKit use the same keys, so `manifest::chain_keys` finds a layer either one unpacked.
`manifest::snapshot_label` gives the label, written on the image's config, that keeps the image's
top snapshot.

## Leases

A lease keeps what is made under it from containerd's garbage collector, before anything else
refers to it. For example, a client pushing an image to the registry sends the layers first and the
manifest last. Until the manifest arrives, no image record refers to the layers, and the collector
would remove them without the upload lease.

Pamir has three kinds of lease, marked by the label `pamir.dev/lease`:

| Kind | Holds |
|---|---|
| `start` | a container's writable layer, until the container exists |
| `unpack` | one unpack's snapshots, until the image's config carries the label for its top snapshot |
| `upload` | the blobs pushed to one repository, until a manifest names them |

`Lease::read` uses the label to tell a lease Pamir made from one that another program made, such
as a builder. `lease::filter` gives the filter that lists one kind.

`pamird` keeps one start lease in each containerd namespace, with the id `pamir-start`, and puts
every new container's writable layer under it. A lease made and deleted for each start would slow
every start down.

An upload lease also carries its repository, in the label `pamir.dev/repository`, and the time it
ends, in containerd's own label `containerd.io/gc.expire`. containerd removes the lease after that
time.

## The reserve

Pamir keeps a reserve of free space, 5 GB by default, on each filesystem that containerd's store is
on, so that a push, a pull, or an unpack cannot fill the disk. containerd may keep its content and
its snapshots on different filesystems, so `reserve::may_begin` checks each filesystem that receives
an operation's writes:

| Operation | Filesystems checked |
|---|---|
| a push | the content filesystem |
| an unpack | the snapshot filesystem |
| a pull from an outside registry | both |

An operation does not begin while one of its filesystems has less than the reserve free.
`reserve::free_bytes` reads the free space `df` shows. containerd runs as root and may write a
little more, so the check refuses a little early and never late.
