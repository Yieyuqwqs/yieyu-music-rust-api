pluginManagement { repositories { maven { url = uri("https://maven.aliyun.com/repository/gradle-plugin") }; maven { url = uri("https://maven.aliyun.com/repository/public") }; google(); mavenCentral(); gradlePluginPortal() } }
dependencyResolutionManagement { repositories { maven { url = uri("https://maven.aliyun.com/repository/public") }; maven { url = uri("https://maven.aliyun.com/repository/google") }; google(); mavenCentral() } }
rootProject.name = "yieyu-panel"
include(":app")
