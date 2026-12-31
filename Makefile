APP_NAME := DBIBackend
APP_DIR := build/$(APP_NAME).app
BIN := target/release/dbibackend-mac

.PHONY: all build app install clean

all: app

build:
	cargo build --release

app: build
	rm -rf "$(APP_DIR)"
	mkdir -p "$(APP_DIR)/Contents/MacOS" "$(APP_DIR)/Contents/Resources"
	cp "$(BIN)" "$(APP_DIR)/Contents/MacOS/$(APP_NAME)"
	cp Info.plist "$(APP_DIR)/Contents/Info.plist"
	cp DBIBackend.icns "$(APP_DIR)/Contents/Resources/DBIBackend.icns"
	codesign --force --deep --sign - "$(APP_DIR)"

install: app
	rm -rf "/Applications/$(APP_NAME).app"
	cp -R "$(APP_DIR)" "/Applications/$(APP_NAME).app"

clean:
	rm -rf build target
