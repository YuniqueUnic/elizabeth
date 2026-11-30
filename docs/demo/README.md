# Room walkthrough

The walkthrough publishes the English and Chinese screenshots in `docs/images`.
Its pages work without JavaScript or a running Elizabeth instance.

To preview the project-site URLs locally, run these commands from the repository
root and open `http://127.0.0.1:8000/elizabeth/`.

```sh
preview_dir=$(mktemp -d)
python3 docs/demo/build.py "$preview_dir/elizabeth"
python3 -m http.server 8000 --bind 127.0.0.1 --directory "$preview_dir"
```

Select **GitHub Actions** as the repository's Pages source. The **Room
walkthrough** workflow builds pull requests and deploys updates from `main`. It
can also be run manually on `main` after Pages is enabled.

To display the link to an operated instance, set the repository Actions variable
`ELIZABETH_DEMO_URL` to its public HTTPS URL and rerun the workflow. Leaving it
empty omits the link in both languages.
