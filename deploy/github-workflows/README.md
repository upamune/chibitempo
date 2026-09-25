# GitHub Actions workflows

These are the CI (`ci.yml`) and release (`release.yml`) workflows for this
repository. They live here because the automation that created them was not
allowed to write to `.github/workflows/`. To enable them:

```sh
mkdir -p .github/workflows
git mv deploy/github-workflows/*.yml .github/workflows/
```
