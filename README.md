# ghvf

Run Linux containers on Apple Silicon, each in its own lightweight VM.

> [!NOTE]
> **Design stage. Nothing runs yet.** There is no release to install and no benchmark to quote.

The first milestone runs a command from an OCI image in a fresh offline VM:

```text
ghvf run --rm --network none alpine:3.23 echo hello
```

The command line follows Apple's [`container`](https://github.com/apple/container). VMs run on QEMU with Hypervisor.framework, and each QEMU process gets its own macOS sandbox policy.

- [Design for the first milestone](docs/design/standalone-run.md) (in Chinese)
- [GuardedHVF](https://github.com/aeilot/GuardedHVF), the VM launcher this project starts from

## License

[MIT](LICENSE)
