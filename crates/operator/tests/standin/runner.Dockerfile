# Plays the runner in the operator's tests on Kind. It runs as root unless
# its pod says otherwise, and has a folder its user may write to.
FROM docker.io/library/alpine:3.25
RUN mkdir /owned && chown 10001:10001 /owned
COPY runner /usr/local/bin/runner
CMD ["runner", "pod"]
