# frozen_string_literal: true

require "fileutils"
require "rbconfig"

module StoutPkg
  module Installer
    BINARY_NAME = "stout"

    class << self
      def cache_dir
        dir = if RbConfig::CONFIG["host_os"] =~ /darwin/i
                File.join(Dir.home, "Library", "Caches", "stout-pkg")
              else
                File.join(ENV.fetch("XDG_CACHE_HOME", File.join(Dir.home, ".cache")), "stout-pkg")
              end
        FileUtils.mkdir_p(dir)
        dir
      end

      def binary_path
        File.join(cache_dir, BINARY_NAME)
      end

      def version_file
        File.join(cache_dir, "version")
      end

      def download_binary(version = nil)
        version ||= "v#{VERSION}"

        # Reuse the cached binary when it matches the requested version.
        if File.exist?(binary_path) && File.exist?(version_file)
          return binary_path if File.read(version_file).strip == version
        end

        script = File.expand_path("fetch-binary.sh", __dir__)
        puts "Downloading stout #{version}..."
        system("sh", script, binary_path, version) ||
          raise(Error, "failed to download stout #{version}")
        File.write(version_file, version)
        puts "stout installed to #{binary_path}"
        binary_path
      end

      def ensure_binary
        return binary_path if File.exist?(binary_path)

        download_binary
      end
    end
  end
end
