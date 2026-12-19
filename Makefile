# Local development only. Never inherit a user's database or cluster for tests.
unexport TEST_DATABASE_URL DATABASE_URL GRATEFUL_TEST_KUBECONFIG GPUI_KIT_DRIVER
.NOTPARALLEL:
.PHONY: help doctor dogfood build check server qa explore charts cluster images perf release

help:
	@echo 'make dogfood  Build, check, test with Postgres, check charts and drive the Mac app'
	@echo 'make doctor   Check prerequisites without installing or signing in'
	@echo 'make build    Build the locked workspace'
	@echo 'make check    Format check, strict Clippy and ordinary workspace tests'
	@echo 'make server   Run the full server suite on disposable Postgres'
	@echo 'make qa       Test a real desktop run, diff and commit; save screenshots'
	@echo 'make explore  Drive a private Mac window on stdin; quit to finish'
	@echo 'make charts   Check both database configurations without deploying'
	@echo 'make perf     Time large screenshot processing'
	@echo 'make release  Build local release binaries without the driver'
	@echo 'make images   Build local images and run pod tests (Docker Desktop, network)'
	@echo 'make cluster  Run the operator on disposable Kind (Docker, network)'

doctor:
	@missing=0; for tool in git cargo rustc rustfmt cargo-clippy python3 initdb pg_ctl helm; do \
		command -v $$tool || { echo "Missing: $$tool"; missing=1; }; \
	done; \
	echo 'Optional tools:'; for tool in lldb gh docker kind kubectl; do \
		command -v $$tool || echo "Not found: $$tool"; \
	done; \
	echo 'Desktop QA needs a graphical Mac. Cloud checks need a running local Docker engine.'; \
	df -h .; exit $$missing
	cargo --version
	rustc --version
	cargo fmt --version
	cargo clippy --version

dogfood: doctor build check server charts qa
	@echo 'Local checks passed. Release, image and Kind builds are separate targets.'

build:
	cargo build --locked --workspace

check:
	cargo fmt --check
	cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
	@echo 'Workspace tests only. Use make server for Postgres and make cluster for Kind.'
	cargo test --locked --workspace

server:
	dev/postgres cargo test --locked -p server

qa explore:
	@test "$$(uname -s)" = Darwin || { echo 'Desktop QA requires a graphical Mac.' >&2; exit 1; }
	cargo test --locked -p desktop --features driver --test dogfood $(if $(filter qa,$@),desktop,explore) -- --ignored --exact --nocapture

charts:
	bash -n deploy/kind.sh
	bash -n dev/cloud
	helm lint --strict deploy/chart
	helm template grateful deploy/chart --namespace grateful >/dev/null
	helm template grateful deploy/chart --namespace grateful --set postgres.enabled=false --set database.existingSecret=fixture >/dev/null

perf:
	cargo test --locked -p runner-core --lib picture::tests::time_a_large_screenshot -- --ignored --exact --nocapture

release:
	cargo build --locked --workspace --release

cluster images:
	dev/cloud $@
